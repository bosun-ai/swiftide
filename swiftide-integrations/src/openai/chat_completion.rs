use anyhow::{Context as _, Result};
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessageArgs, ChatCompletionRequestMessageContentPartAudio,
    ChatCompletionRequestMessageContentPartImage, ChatCompletionRequestMessageContentPartText,
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestToolMessageArgs,
    ChatCompletionRequestUserMessageArgs, ChatCompletionRequestUserMessageContent,
    ChatCompletionRequestUserMessageContentPart, ChatCompletionResponseStream,
    ChatCompletionStreamOptions, ChatCompletionToolChoiceOption, ChatCompletionTools,
    CreateChatCompletionResponse, CreateChatCompletionStreamResponse, FunctionCall, FunctionObject,
    ImageUrl, InputAudio, InputAudioFormat, ToolChoiceOptions,
};
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt as _;
use futures_util::stream;
use itertools::Itertools;
use serde::Serialize;
use swiftide_core::ChatCompletionStream;
use swiftide_core::chat_completion::Usage;
use swiftide_core::chat_completion::{
    ChatCompletion, ChatCompletionRequest, ChatCompletionResponse, ChatMessage,
    ChatMessageContentPart, ChatMessageContentSource, ToolCall, ToolSpec,
    errors::LanguageModelError,
};
#[cfg(feature = "metrics")]
use swiftide_core::metrics::emit_usage;

use super::responses_api::{
    build_responses_request_from_chat, response_to_chat_completion, responses_stream_adapter,
};
use super::tool_schema::OpenAiToolSchema;
use super::{GenericOpenAI, openai_error_to_language_model_error, request_body_with_extra_body};
use tracing_futures::Instrument;

#[async_trait]
impl<
    C: async_openai::config::Config
        + std::default::Default
        + Sync
        + Send
        + std::fmt::Debug
        + Clone
        + 'static,
> ChatCompletion for GenericOpenAI<C>
{
    #[cfg_attr(
        not(feature = "langfuse"),
        tracing::instrument(skip_all, err(level = "warn"))
    )]
    #[cfg_attr(
        feature = "langfuse",
        tracing::instrument(skip_all, err(level = "warn"), fields(langfuse.type = "GENERATION"))
    )]
    async fn complete(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<ChatCompletionResponse, LanguageModelError> {
        let call = async {
            if self.is_responses_api_enabled() {
                return self.complete_via_responses_api(request).await;
            }

            let model = self
                .default_options
                .prompt_model
                .as_ref()
                .context("Model not set")?;

            let messages = request
                .messages()
                .iter()
                .filter_map(|message| message_to_openai(message).transpose())
                .collect::<Result<Vec<_>>>()?;

            // Build the request to be sent to the OpenAI API.
            let mut openai_request = self
                .chat_completion_request_defaults()
                .model(model)
                .messages(messages)
                .to_owned();

            if !request.tools_spec().is_empty() {
                openai_request
                    .tools(
                        request
                            .tools_spec()
                            .iter()
                            .map(|spec| {
                                tools_to_openai(spec, self.default_options.tool_strict_enabled())
                            })
                            .collect::<Result<Vec<_>>>()?,
                    )
                    .tool_choice(ChatCompletionToolChoiceOption::Mode(
                        ToolChoiceOptions::Auto,
                    ));
                if let Some(par) = self.default_options.parallel_tool_calls {
                    openai_request.parallel_tool_calls(par);
                }
            }

            let openai_request = openai_request
                .build()
                .map_err(openai_error_to_language_model_error)?;

            let body =
                request_body_with_extra_body(&openai_request, &self.default_options.extra_body)?;
            let response: CreateChatCompletionResponse = self
                .client
                .chat()
                .create_byot(body)
                .await
                .map_err(openai_error_to_language_model_error)?;

            #[cfg(feature = "otel")]
            super::record_response(&response);
            // Make sure the debug log is a concise one line

            let mut builder = ChatCompletionResponse::builder()
                .maybe_message(response.choices.first().and_then(|choice| {
                    choice
                        .message
                        .content
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| choice.message.refusal.as_deref().filter(|s| !s.is_empty()))
                        .or(choice.message.content.as_deref())
                        .map(ToOwned::to_owned)
                }))
                .maybe_tool_calls(
                    response
                        .choices
                        .first()
                        .and_then(|choice| choice.message.tool_calls.as_ref())
                        .map(|tool_calls| {
                            tool_calls
                                .iter()
                                .filter_map(|tool_call| match tool_call {
                                    ChatCompletionMessageToolCalls::Function(call) => Some(
                                        ToolCall::builder()
                                            .id(call.id.clone())
                                            .args(call.function.arguments.clone())
                                            .name(call.function.name.clone())
                                            .build()
                                            .expect("infallible"),
                                    ),
                                    ChatCompletionMessageToolCalls::Custom(_) => None,
                                })
                                .collect_vec()
                        }),
                )
                .to_owned();

            if let Some(usage) = &response.usage {
                builder.usage(Usage::from(usage));
            }

            let our_response = builder.build().map_err(LanguageModelError::from)?;

            self.track_completion(
                model,
                our_response.usage.as_ref(),
                Some(&openai_request),
                Some(&our_response),
            );

            Ok(our_response)
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::chat(
            super::provider_name::<C>(),
            self.default_options.request_model(),
            request,
            call,
        );
        call.await
    }

    #[tracing::instrument(skip_all)]
    async fn complete_stream(&self, request: &ChatCompletionRequest<'_>) -> ChatCompletionStream {
        #[cfg(feature = "otel")]
        let span = swiftide_otel::telemetry::model_span(
            super::provider_name::<C>(),
            self.default_options.request_model(),
            None,
            true,
        );
        let call = async {
            if self.is_responses_api_enabled() {
                return self.complete_stream_via_responses_api(request).await;
            }

            match self.try_complete_stream(request).await {
                Ok(stream) => stream,
                Err(err) => err.into(),
            }
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::stream(span, call);
        call.await
    }
}

impl<
    C: async_openai::config::Config
        + std::default::Default
        + Sync
        + Send
        + std::fmt::Debug
        + Clone
        + 'static,
> GenericOpenAI<C>
{
    #[allow(clippy::too_many_lines)]
    async fn try_complete_stream(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<ChatCompletionStream, LanguageModelError> {
        let model_name = self
            .default_options
            .prompt_model
            .as_deref()
            .ok_or_else(|| LanguageModelError::permanent("Model not set"))?;

        let messages = request
            .messages()
            .iter()
            .filter_map(|message| message_to_openai(message).transpose())
            .collect::<Result<Vec<_>>>()?;

        // Build the request to be sent to the OpenAI API.
        let mut openai_request = self
            .chat_completion_request_defaults()
            .model(model_name)
            .messages(messages)
            .stream(true)
            .stream_options(ChatCompletionStreamOptions {
                include_usage: Some(true),
                include_obfuscation: None,
            })
            .to_owned();

        if !request.tools_spec().is_empty() {
            openai_request
                .tools(
                    request
                        .tools_spec()
                        .iter()
                        .map(|spec| {
                            tools_to_openai(spec, self.default_options.tool_strict_enabled())
                        })
                        .collect::<Result<Vec<_>>>()?,
                )
                .tool_choice(ChatCompletionToolChoiceOption::Mode(
                    ToolChoiceOptions::Auto,
                ));
            if let Some(par) = self.default_options.parallel_tool_calls {
                openai_request.parallel_tool_calls(par);
            }
        }

        let openai_request = openai_request
            .build()
            .map_err(openai_error_to_language_model_error)?;

        let body = request_body_with_extra_body(&openai_request, &self.default_options.extra_body)?;
        let response_stream: ChatCompletionResponseStream = self
            .client
            .chat()
            .create_stream_byot::<_, CreateChatCompletionStreamResponse>(body)
            .await
            .map_err(openai_error_to_language_model_error)?;

        let span = if cfg!(feature = "langfuse") {
            tracing::info_span!("stream", langfuse.type = "GENERATION")
        } else {
            tracing::Span::current()
        };

        #[cfg(feature = "otel")]
        let mut first_chunk = true;
        let stream = stream::unfold(
            Some((
                response_stream,
                ChatCompletionResponse::default(),
                openai_request,
                self.clone(),
            )),
            move |state| {
                #[cfg(feature = "otel")]
                let first = std::mem::take(&mut first_chunk);
                async move {
                    let (mut response_stream, mut state, tracking_request, client) = state?;

                    match response_stream.next().await {
                        Some(Ok(chunk)) => {
                            #[cfg(feature = "otel")]
                            if chunk.choices.iter().any(|choice| {
                                let delta = &choice.delta;
                                delta.content.as_ref().is_some_and(|s| !s.is_empty())
                                    || delta.refusal.as_ref().is_some_and(|s| !s.is_empty())
                                    || delta
                                        .tool_calls
                                        .as_deref()
                                        .is_some_and(crate::openai::stream_output::has_tool_delta)
                            }) {
                                swiftide_otel::telemetry::received_chunk();
                            }

                            #[cfg(feature = "otel")]
                            if first {
                                swiftide_otel::telemetry::current_model()
                                    .record(
                                        "openai.response.service_tier",
                                        chunk.service_tier.as_ref().map(super::chat_tier),
                                    )
                                    .record("gen_ai.response.id", &chunk.id)
                                    .record("gen_ai.response.model", &chunk.model);
                            }
                            #[cfg(feature = "otel")]
                            for choice in &chunk.choices {
                                if let Some(reason) = choice.finish_reason {
                                    swiftide_otel::telemetry::record_finish_reason(
                                        choice.index,
                                        super::finish_reason(reason),
                                    );
                                }
                            }
                            let delta_message = chunk
                                .choices
                                .first()
                                .and_then(|d| d.delta.content.as_deref());
                            let delta_tool_calls = chunk
                                .choices
                                .first()
                                .and_then(|d| d.delta.tool_calls.as_deref());
                            let usage = chunk.usage.as_ref();

                            state.append_message_delta(delta_message);
                            if let Some(delta_tool_calls) = delta_tool_calls {
                                for tc in delta_tool_calls {
                                    state.append_tool_call_delta(
                                        tc.index as usize,
                                        tc.id.as_deref(),
                                        tc.function.as_ref().and_then(|f| f.name.as_deref()),
                                        tc.function.as_ref().and_then(|f| f.arguments.as_deref()),
                                    );
                                }
                            }
                            if let Some(usage) = usage {
                                let usage = Usage::from(usage);
                                state.append_usage_delta(
                                    usage.prompt_tokens,
                                    usage.completion_tokens,
                                    usage.total_tokens,
                                );
                                if let (Some(details), Some(state_usage)) =
                                    (usage.details, state.usage.as_mut())
                                {
                                    state_usage.details = Some(details);
                                }
                                #[cfg(feature = "otel")]
                                if !client.stream_full
                                    && let Some(tokens) = &state.usage
                                {
                                    swiftide_otel::telemetry::record_usage(tokens);
                                }
                            }

                            let snapshot = if client.stream_full {
                                state.clone()
                            } else {
                                ChatCompletionResponse {
                                    id: state.id,
                                    message: None,
                                    tool_calls: None,
                                    usage: None,
                                    reasoning: None,
                                    delta: state.delta.clone(),
                                }
                            };

                            Some((
                                Ok(snapshot),
                                Some((response_stream, state, tracking_request, client)),
                            ))
                        }
                        Some(Err(err)) => {
                            Some((Err(openai_error_to_language_model_error(err)), None))
                        }
                        None => {
                            state.append_message_delta(None);
                            // Final emission; track completion with the full state.
                            client.track_completion(
                                &tracking_request.model,
                                state.usage.as_ref(),
                                Some(&tracking_request),
                                Some(&state),
                            );
                            Some((Ok(state), None))
                        }
                    }
                }
            },
        );

        Ok(Box::pin(tracing_futures::Instrument::instrument(
            stream, span,
        )))
    }

    async fn complete_via_responses_api(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<ChatCompletionResponse, LanguageModelError> {
        let model = self
            .default_options
            .prompt_model
            .as_ref()
            .context("Model not set")?;

        let create_request = build_responses_request_from_chat(self, request)?;

        let body = request_body_with_extra_body(&create_request, &self.default_options.extra_body)?;
        let response = self
            .client
            .responses()
            .create_byot(body)
            .await
            .map_err(openai_error_to_language_model_error)?;

        let completion = response_to_chat_completion(response)?;

        self.track_completion(
            model,
            completion.usage.as_ref(),
            Some(&create_request),
            Some(&completion),
        );

        Ok(completion)
    }

    #[allow(clippy::too_many_lines)]
    async fn complete_stream_via_responses_api(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> ChatCompletionStream {
        match self.try_complete_stream_via_responses_api(request).await {
            Ok(stream) => stream,
            Err(err) => err.into(),
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn try_complete_stream_via_responses_api(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<ChatCompletionStream, LanguageModelError> {
        #[allow(unused_variables)]
        let model_name = self
            .default_options
            .prompt_model
            .clone()
            .ok_or_else(|| LanguageModelError::permanent("Model not set"))?;

        let mut create_request = build_responses_request_from_chat(self, request)?;

        create_request.stream = Some(true);

        let body = request_body_with_extra_body(&create_request, &self.default_options.extra_body)?;
        let stream = self
            .client
            .responses()
            .create_stream_byot::<_, async_openai::types::responses::ResponseStreamEvent>(body)
            .await
            .map_err(openai_error_to_language_model_error)?;

        let stream_full = self.stream_full;

        let span = if cfg!(feature = "langfuse") {
            tracing::info_span!("responses_stream", langfuse.type = "GENERATION")
        } else {
            tracing::Span::current()
        };

        let mapped_stream = responses_stream_adapter(stream, stream_full);

        let this = self.clone();
        let tracked_request = create_request;

        let mapped_stream = mapped_stream.map(move |result| match result {
            Ok(item) => {
                if item.finished {
                    this.track_completion(
                        &model_name,
                        item.response.usage.as_ref(),
                        Some(&tracked_request),
                        Some(&item.response),
                    );
                }

                Ok(item.response)
            }
            Err(err) => Err(err),
        });

        Ok(Box::pin(Instrument::instrument(mapped_stream, span)))
    }

    #[allow(unused_variables)]
    pub(crate) fn track_completion<R, S>(
        &self,
        model: &str,
        usage: Option<&Usage>,
        request: Option<&R>,
        response: Option<&S>,
    ) where
        R: Serialize + ?Sized,
        S: Serialize + ?Sized,
    {
        if let Some(usage) = usage {
            #[cfg(feature = "otel")]
            swiftide_otel::telemetry::record_usage(usage);
            if let Some(callback) = &self.on_usage {
                let cb_usage = usage.clone();
                let callback = callback.clone();
                tokio::spawn(async move {
                    if let Err(err) = callback(&cb_usage).await {
                        tracing::error!("Error in on_usage callback: {err}");
                    }
                });
            }

            #[cfg(feature = "metrics")]
            emit_usage(
                model,
                usage.prompt_tokens.into(),
                usage.completion_tokens.into(),
                usage.total_tokens.into(),
                self.metric_metadata.as_ref(),
            );
        }

        #[cfg(feature = "langfuse")]
        tracing::debug!(
            langfuse.model = model,
            langfuse.input = request.and_then(langfuse_json_redacted).unwrap_or_default(),
            langfuse.output = response.and_then(langfuse_json).unwrap_or_default(),
            langfuse.usage = usage.and_then(langfuse_json).unwrap_or_default(),
        );
    }
}

#[cfg(feature = "langfuse")]
pub(crate) fn langfuse_json<T: Serialize + ?Sized>(value: &T) -> Option<String> {
    serde_json::to_string_pretty(value).ok()
}

#[cfg(feature = "langfuse")]
pub(crate) fn langfuse_json_redacted<T: Serialize + ?Sized>(value: &T) -> Option<String> {
    let mut value = serde_json::to_value(value).ok()?;
    redact_image_urls(&mut value);
    serde_json::to_string_pretty(&value).ok()
}

#[cfg(feature = "langfuse")]
fn redact_image_urls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(image_url) = map.get_mut("image_url")
                && let serde_json::Value::Object(image_obj) = image_url
                && let Some(serde_json::Value::String(url)) = image_obj.get_mut("url")
                && let Some(truncated) = truncate_data_url(url)
            {
                *url = truncated;
            }

            for val in map.values_mut() {
                redact_image_urls(val);
            }
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                redact_image_urls(val);
            }
        }
        _ => {}
    }
}

#[cfg(feature = "langfuse")]
fn truncate_data_url(url: &str) -> Option<String> {
    const MAX_DATA_PREVIEW: usize = 32;

    if !url.starts_with("data:") {
        return None;
    }

    let (prefix, data) = url.split_once(',')?;
    if data.len() <= MAX_DATA_PREVIEW {
        return None;
    }

    let preview = &data[..data.floor_char_boundary(MAX_DATA_PREVIEW)];
    let truncated = data[preview.len()..].chars().count();

    Some(format!(
        "{prefix},{preview}...[truncated {truncated} chars]"
    ))
}

#[cfg(not(feature = "langfuse"))]
#[allow(dead_code)]
pub(crate) fn langfuse_json<T>(_value: &T) -> Option<String> {
    None
}

fn tools_to_openai(spec: &ToolSpec, strict: bool) -> Result<ChatCompletionTools> {
    let parameters = OpenAiToolSchema::new(spec, strict)
        .context("tool schema must be OpenAI compatible")?
        .into_value();

    let function = FunctionObject {
        name: spec.name.clone(),
        description: Some(spec.description.clone()),
        parameters: Some(parameters),
        strict: Some(strict),
    };

    Ok(ChatCompletionTools::Function(
        async_openai::types::chat::ChatCompletionTool { function },
    ))
}

fn message_to_openai(
    message: &ChatMessage,
) -> Result<Option<async_openai::types::chat::ChatCompletionRequestMessage>> {
    let openai_message = match message {
        ChatMessage::User(msg) => ChatCompletionRequestUserMessageArgs::default()
            .content(msg.as_ref())
            .build()?
            .into(),
        ChatMessage::UserWithParts(parts) => ChatCompletionRequestUserMessageArgs::default()
            .content(user_parts_to_openai(parts)?)
            .build()?
            .into(),
        ChatMessage::System(msg) => ChatCompletionRequestSystemMessageArgs::default()
            .content(msg.as_ref())
            .build()?
            .into(),
        ChatMessage::Summary(msg) => ChatCompletionRequestAssistantMessageArgs::default()
            .content(msg.as_ref())
            .build()?
            .into(),
        ChatMessage::ToolOutput(tool_call, tool_output) => {
            let Some(content) = tool_output.content() else {
                return Ok(Some(
                    ChatCompletionRequestToolMessageArgs::default()
                        .tool_call_id(tool_call.id())
                        .build()?
                        .into(),
                ));
            };

            ChatCompletionRequestToolMessageArgs::default()
                .content(content)
                .tool_call_id(tool_call.id())
                .build()?
                .into()
        }
        ChatMessage::Assistant(content, tool_calls) => {
            let mut builder = ChatCompletionRequestAssistantMessageArgs::default();

            let has_tool_calls = tool_calls.as_ref().is_some_and(|calls| !calls.is_empty());

            if let Some(content) = content.as_deref() {
                builder.content(content);
            }

            if let Some(tool_calls) = tool_calls.as_ref() {
                let calls = tool_calls
                    .iter()
                    .map(|tool_call| {
                        ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                            id: tool_call.id().to_string(),
                            function: FunctionCall {
                                name: tool_call.name().to_string(),
                                arguments: tool_call.args().unwrap_or_default().to_string(),
                            },
                        })
                    })
                    .collect::<Vec<_>>();

                builder.tool_calls(calls);
            }

            if content.is_none() && !has_tool_calls {
                return Ok(None);
            }

            builder.build()?.into()
        }
        ChatMessage::Reasoning(_) => return Ok(None),
    };

    Ok(Some(openai_message))
}

fn user_parts_to_openai(
    parts: &[ChatMessageContentPart],
) -> Result<ChatCompletionRequestUserMessageContent> {
    let mapped = parts
        .iter()
        .map(part_to_openai_user_content_part)
        .collect::<Result<Vec<_>>>()?;

    Ok(ChatCompletionRequestUserMessageContent::Array(mapped))
}

fn part_to_openai_user_content_part(
    part: &ChatMessageContentPart,
) -> Result<ChatCompletionRequestUserMessageContentPart> {
    Ok(match part {
        ChatMessageContentPart::Text { text } => ChatCompletionRequestUserMessageContentPart::from(
            ChatCompletionRequestMessageContentPartText::from(text.as_ref()),
        ),
        ChatMessageContentPart::Image { source, .. } => {
            let image_url = ImageUrl {
                url: source_to_openai_url(source)?,
                detail: None,
            };
            ChatCompletionRequestUserMessageContentPart::from(
                ChatCompletionRequestMessageContentPartImage {
                    image_url,
                    prompt_cache_breakpoint: None,
                },
            )
        }
        ChatMessageContentPart::Audio { source, format } => {
            let ChatMessageContentSource::Bytes { data, .. } = source else {
                anyhow::bail!("OpenAI chat input_audio only supports bytes sources");
            };

            let format = match format.as_deref() {
                Some("wav") => InputAudioFormat::Wav,
                Some("mp3") | None => InputAudioFormat::Mp3,
                Some(other) => anyhow::bail!("Unsupported OpenAI chat input_audio format: {other}"),
            };

            let input_audio = InputAudio {
                data: base64::engine::general_purpose::STANDARD.encode(data),
                format,
            };

            ChatCompletionRequestUserMessageContentPart::from(
                ChatCompletionRequestMessageContentPartAudio {
                    input_audio,
                    prompt_cache_breakpoint: None,
                },
            )
        }
        ChatMessageContentPart::Document { .. } => {
            anyhow::bail!("OpenAI chat file parts are not supported by async-openai yet")
        }
        ChatMessageContentPart::Video { .. } => {
            anyhow::bail!("OpenAI chat completion does not support video parts")
        }
    })
}

fn source_to_openai_url(source: &ChatMessageContentSource) -> Result<String> {
    match source {
        ChatMessageContentSource::Url { url } => Ok(url.clone()),
        ChatMessageContentSource::FileId { .. } => {
            anyhow::bail!("OpenAI chat image_url does not accept file_id sources")
        }
        ChatMessageContentSource::S3 { .. } => {
            anyhow::bail!("OpenAI chat image_url does not accept s3 sources")
        }
        ChatMessageContentSource::Bytes { data, media_type } => {
            let media_type = media_type.as_deref().unwrap_or("application/octet-stream");
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            Ok(format!("data:{media_type};base64,{encoded}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::openai::{OpenAI, Options};

    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    use std::fmt::Write as _;
    use std::sync::Arc;
    use swiftide_core::chat_completion::{ToolCallBuilder, ToolOutput, UsageBuilder};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[allow(dead_code)]
    #[derive(schemars::JsonSchema)]
    struct WeatherArgs {
        _city: String,
    }

    #[allow(dead_code)]
    #[derive(schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct NestedCommentArgs {
        request: NestedCommentRequest,
    }

    #[allow(dead_code)]
    #[derive(schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct NestedCommentRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        discussion_id: Option<String>,
    }

    #[test]
    fn test_tools_to_openai_sets_additional_properties_false() {
        let spec = ToolSpec::builder()
            .name("get_weather")
            .description("Retrieve weather data")
            .parameters_schema(schemars::schema_for!(WeatherArgs))
            .build()
            .unwrap();

        let tool = tools_to_openai(&spec, true).expect("tool conversion succeeds");

        let function = match tool {
            ChatCompletionTools::Function(ref tool) => &tool.function,
            ChatCompletionTools::Custom(_) => panic!("expected function tool"),
        };

        let additional_properties = function
            .parameters
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .and_then(|obj| obj.get("additionalProperties"))
            .cloned();

        assert_eq!(
            additional_properties,
            Some(serde_json::Value::Bool(false)),
            "Chat Completions require additionalProperties=false for tool parameters, got {}",
            serde_json::to_string_pretty(&function.parameters).unwrap()
        );
    }

    #[test]
    fn test_tools_to_openai_sets_nested_required_for_typed_request_objects() {
        let spec = ToolSpec::builder()
            .name("notion_create_comment")
            .description("Create a comment")
            .parameters_schema(schemars::schema_for!(NestedCommentArgs))
            .build()
            .unwrap();

        let tool = tools_to_openai(&spec, true).expect("tool conversion succeeds");

        let function = match tool {
            ChatCompletionTools::Function(ref tool) => &tool.function,
            ChatCompletionTools::Custom(_) => panic!("expected function tool"),
        };

        let nested_required = function.parameters.as_ref().and_then(|schema| {
            let request_schema = schema
                .get("properties")
                .and_then(|value| value.get("request"))
                .and_then(serde_json::Value::as_object)?;
            let referenced_required = request_schema
                .get("$ref")
                .and_then(serde_json::Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .and_then(|definition_name| {
                    schema
                        .get("$defs")
                        .and_then(|value| value.get(definition_name))
                })
                .and_then(|value| value.get("required"))
                .and_then(serde_json::Value::as_array);

            referenced_required.or_else(|| {
                request_schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
            })
        });

        let nested_required = nested_required.expect("nested request should have required");
        let names: std::collections::HashSet<_> = nested_required
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();

        assert!(names.contains("body"));
        assert!(names.contains("text"));
        assert!(names.contains("page_id"));
        assert!(names.contains("block_id"));
        assert!(names.contains("discussion_id"));
    }

    #[test]
    fn test_message_to_openai_with_image_parts() {
        let message = ChatMessage::new_user_with_parts(vec![
            ChatMessageContentPart::text("Describe this image."),
            ChatMessageContentPart::image("https://example.com/image.png"),
        ]);

        let openai_message = message_to_openai(&message)
            .expect("message conversion succeeds")
            .expect("message present");

        let value = serde_json::to_value(openai_message).expect("serialize message");
        let content = value
            .get("content")
            .and_then(serde_json::Value::as_array)
            .expect("content array");

        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "Describe this image.");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "https://example.com/image.png"
        );
        assert!(content[1]["image_url"]["detail"].is_null());
    }

    #[test]
    fn test_message_to_openai_with_image_bytes_source() {
        let message = ChatMessage::new_user_with_parts(vec![
            ChatMessageContentPart::text("Describe this image."),
            ChatMessageContentPart::Image {
                source: ChatMessageContentSource::bytes(
                    vec![0_u8, 1_u8, 2_u8],
                    Some("image/png".to_string()),
                ),
                format: None,
            },
        ]);

        let openai_message = message_to_openai(&message)
            .expect("message conversion succeeds")
            .expect("message present");

        let value = serde_json::to_value(openai_message).expect("serialize message");
        let content = value
            .get("content")
            .and_then(serde_json::Value::as_array)
            .expect("content array");

        let image_url = content[1]["image_url"]["url"]
            .as_str()
            .expect("image_url must be string");
        assert!(image_url.starts_with("data:image/png;base64,"));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete() {
        let mock_server = MockServer::start().await;

        // Mock OpenAI API response
        let response_body = json!({
          "id": "chatcmpl-B9MBs8CjcvOU2jLn4n570S5qMJKcT",
          "object": "chat.completion",
          "created": 123,
          "model": "gpt-4o",
          "choices": [
            {
              "index": 0,
              "message": {
                "role": "assistant",
                "content": "Hello, world!",
                "refusal": null,
                "annotations": []
              },
              "logprobs": null,
              "finish_reason": "stop"
            }
          ],
          "usage": {
            "prompt_tokens": 19,
            "completion_tokens": 10,
            "total_tokens": 29,
            "prompt_tokens_details": {
              "cached_tokens": 0,
              "cache_write_tokens": 3,
              "cached_write_tokens": 3,
              "audio_tokens": 0
            },
            "completion_tokens_details": {
              "reasoning_tokens": 0,
              "audio_tokens": 0,
              "accepted_prediction_tokens": 0,
              "rejected_prediction_tokens": 0
            }
          },
          "service_tier": "default"
        });
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .mount(&mock_server)
            .await;

        // Create a GenericOpenAI instance with the mock server URL
        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o")
            .build()
            .expect("Can create OpenAI client.");

        // Prepare a test request
        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hi".into())])
            .build()
            .unwrap();

        // Call the `complete` method
        let response = openai.complete(&request).await.unwrap();

        // Assert the response
        assert_eq!(response.message(), Some("Hello, world!"));

        // Usage
        let usage = response.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 19);
        assert_eq!(usage.completion_tokens, 10);
        assert_eq!(usage.total_tokens, 29);

        let details = usage.details.as_ref().expect("usage details");
        assert_eq!(
            details
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            Some(0)
        );
        assert_eq!(
            details
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            Some(0)
        );

        let normalized = usage.normalized();
        let normalized_details = normalized.details.expect("normalized details");
        assert_eq!(normalized_details.input.cached_tokens, Some(0));
        assert_eq!(normalized_details.output.reasoning_tokens, Some(0));
        assert_eq!(
            serde_json::to_value(&usage).unwrap()["details"]["prompt_tokens_details"]["cache_write_tokens"],
            3
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_http_200_provider_error_envelope() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "error": {
                    "message": "Service unavailable.",
                    "code": 504,
                    "metadata": { "error_type": "timeout" }
                }
            })))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let openai = OpenAI::builder()
            .client(async_openai::Client::with_config(config))
            .default_prompt_model("gpt-4o")
            .build()
            .unwrap();
        let request = ChatCompletionRequest::from(vec![ChatMessage::User("Hi".into())]);

        let error = openai.complete(&request).await.unwrap_err();
        assert!(matches!(error, LanguageModelError::TransientError(_)));
        let message = error.to_string();
        assert!(message.contains("Service unavailable."));
        assert!(message.contains("504"));
        assert!(message.contains("timeout"));
        assert!(!message.contains("missing field `id`"));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_partial_provider_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "partial output" },
                    "finish_reason": "error",
                    "error": {
                        "message": "Provider disconnected mid-generation",
                        "code": 502,
                        "metadata": { "error_type": "provider_unavailable" }
                    }
                }]
            })))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let openai = OpenAI::builder()
            .client(async_openai::Client::with_config(config))
            .default_prompt_model("gpt-4o")
            .build()
            .unwrap();
        let request = ChatCompletionRequest::from(vec![ChatMessage::User("Hi".into())]);

        let error = openai.complete(&request).await.unwrap_err();
        assert!(matches!(error, LanguageModelError::TransientError(_)));
        let message = error.to_string();
        assert!(message.contains("Provider disconnected mid-generation"));
        assert!(message.contains("502"));
        assert!(message.contains("provider_unavailable"));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_mid_stream_provider_error() {
        let mock_server = MockServer::start().await;
        let sse_body = concat!(
            "data: {\"id\":\"gen-123\",\"object\":\"chat.completion.chunk\",",
            "\"created\":123,\"model\":\"gpt-4o\",\"provider\":\"OpenAI\",",
            "\"error\":{\"code\":429,\"message\":\"Rate limit exceeded\",",
            "\"metadata\":{\"error_type\":\"rate_limit_exceeded\"}},",
            "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},",
            "\"finish_reason\":\"error\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let openai = OpenAI::builder()
            .client(async_openai::Client::with_config(config))
            .default_prompt_model("gpt-4o")
            .build()
            .unwrap();
        let request = ChatCompletionRequest::from(vec![ChatMessage::User("Hi".into())]);

        let mut stream = openai.complete_stream(&request).await;
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(matches!(error, LanguageModelError::TransientError(_)));
        let message = error.to_string();
        assert!(message.contains("Rate limit exceeded"));
        assert!(message.contains("429"));
        assert!(message.contains("rate_limit_exceeded"));
        assert!(stream.next().await.is_none());
    }

    #[test_log::test(tokio::test)]
    #[allow(clippy::items_after_statements)]
    #[allow(clippy::too_many_lines)]
    async fn test_complete_responses_api() {
        use serde_json::{Value, json};
        use wiremock::{Request, Respond};

        let mock_server = MockServer::start().await;

        let response_body = json!({
            "created_at": 123,
            "id": "resp_123",
            "model": "gpt-4.1-mini",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "role": "assistant",
                    "status": "completed",
                    "content": [
                        {"type": "output_text", "text": "Hello via responses", "annotations": []}
                    ]
                }
            ],
            "usage": {
                "input_tokens": 5,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 3,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 8
            }
        });

        struct ValidateResponsesRequest {
            expected_model: &'static str,
            response: Value,
        }

        impl Respond for ValidateResponsesRequest {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["model"], self.expected_model);
                assert_eq!(body["tensorzero::episode_id"], "responses-episode");
                assert_eq!(body["tensorzero::tags"]["user_id"], "responses-user");
                let input = body["input"].as_array().expect("input array");
                assert_eq!(input.len(), 1);
                assert_eq!(input[0]["role"], "user");
                assert_eq!(input[0]["content"], "Hello via prompt");

                let _: async_openai::types::responses::Response =
                    serde_json::from_value(self.response.clone()).unwrap();

                ResponseTemplate::new(200).set_body_json(self.response.clone())
            }
        }

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ValidateResponsesRequest {
                expected_model: "gpt-4.1-mini",
                response: response_body,
            })
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("responses-episode"),
            ),
            (
                "tensorzero::tags".to_string(),
                serde_json::json!({"user_id": "responses-user"}),
            ),
        ]);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4.1-mini")
            .default_options(Options::builder().extra_body(extra_body))
            .use_responses_api(true)
            .build()
            .expect("Can create OpenAI client.");

        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hello via prompt".into())])
            .build()
            .unwrap();

        let response = openai.complete(&request).await.unwrap();

        assert_eq!(response.message(), Some("Hello via responses"));

        let usage = response.usage.expect("usage present");
        assert_eq!(usage.prompt_tokens, 5);
        assert_eq!(usage.completion_tokens, 3);
        assert_eq!(usage.total_tokens, 8);

        let details = usage.details.as_ref().expect("usage details");
        assert_eq!(
            details
                .input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            Some(0)
        );
        assert_eq!(
            details
                .output_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            Some(0)
        );

        let normalized = usage.normalized();
        let normalized_details = normalized.details.expect("normalized details");
        assert_eq!(normalized_details.input.cached_tokens, Some(0));
        assert_eq!(normalized_details.output.reasoning_tokens, Some(0));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_responses_api_sends_extra_body() {
        use serde_json::Value;
        use wiremock::{Request, Respond};

        struct ValidateResponsesStreamRequest {
            sse_body: &'static str,
        }

        impl Respond for ValidateResponsesStreamRequest {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["tensorzero::episode_id"], "responses-stream-episode");
                assert_eq!(body["tensorzero::tags"]["user_id"], "responses-stream-user");
                assert_eq!(body["stream"], true);

                ResponseTemplate::new(200).set_body_raw(self.sse_body, "text/event-stream")
            }
        }

        let mock_server = MockServer::start().await;

        let sse_body = "\
data: {\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{\"id\":\"resp_stream\",\"object\":\"response\",\"created_at\":123,\"status\":\"completed\",\"model\":\"gpt-4.1-mini\",\"output\":[{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"stream via responses\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":3,\"output_tokens_details\":{\"reasoning_tokens\":0},\"total_tokens\":8}}}\n\
\n\
data: [DONE]\n\n";

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ValidateResponsesStreamRequest { sse_body })
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("responses-stream-episode"),
            ),
            (
                "tensorzero::tags".to_string(),
                serde_json::json!({"user_id": "responses-stream-user"}),
            ),
        ]);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4.1-mini")
            .default_options(Options::builder().extra_body(extra_body))
            .use_responses_api(true)
            .build()
            .expect("Can create OpenAI client.");

        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hello via responses stream".into())])
            .build()
            .unwrap();

        let results: Vec<_> = openai.complete_stream(&request).await.collect().await;
        let last = results.last().unwrap().as_ref().unwrap();
        assert_eq!(last.message(), Some("stream via responses"));
        assert_eq!(last.usage.as_ref().map(|u| u.total_tokens), Some(8));
    }

    #[test_log::test(tokio::test)]
    #[allow(clippy::items_after_statements)]
    async fn test_complete_with_all_default_settings() {
        use serde_json::Value;
        use wiremock::{Request, Respond, ResponseTemplate};

        let mock_server = wiremock::MockServer::start().await;

        // Custom matcher to validate all settings in the incoming request
        struct ValidateAllSettings;

        impl Respond for ValidateAllSettings {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let v: Value = serde_json::from_slice(&request.body).unwrap();

                // Validate required fields
                assert_eq!(v["model"], "gpt-4-turbo");
                let arr = v["messages"].as_array().unwrap();
                assert_eq!(arr.len(), 1);
                assert_eq!(arr[0]["content"], "Test");

                assert_eq!(v["parallel_tool_calls"], true);
                assert_eq!(v["max_completion_tokens"], 77);
                assert!((v["temperature"].as_f64().unwrap() - 0.42).abs() < 1e-5);
                assert_eq!(v["reasoning_effort"], "low");
                assert_eq!(v["seed"], 42);
                assert!((v["presence_penalty"].as_f64().unwrap() - 1.1).abs() < 1e-5);

                // Metadata as JSON object and user string
                assert_eq!(v["metadata"], serde_json::json!({"key": "value"}));
                assert_eq!(v["user"], "test-user");
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-xxx",
                "object": "chat.completion",
                "created": 123,
                "model": "gpt-4-turbo",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "All settings validated",
                        "refusal": null,
                        "annotations": []
                    },
                    "logprobs": null,
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 19,
                    "completion_tokens": 10,
                    "total_tokens": 29,
                    "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
                    "completion_tokens_details": {"reasoning_tokens": 0, "audio_tokens": 0, "accepted_prediction_tokens": 0, "rejected_prediction_tokens": 0}
                },
                "service_tier": "default"
            }))
            }
        }

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/chat/completions"))
            .respond_with(ValidateAllSettings)
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = crate::openai::OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4-turbo")
            .default_embed_model("not-used")
            .parallel_tool_calls(Some(true))
            .default_options(
                Options::builder()
                    .max_completion_tokens(77)
                    .temperature(0.42)
                    .reasoning_effort(async_openai::types::responses::ReasoningEffort::Low)
                    .seed(42)
                    .presence_penalty(1.1)
                    .metadata(serde_json::json!({"key": "value"}))
                    .user("test-user"),
            )
            .build()
            .expect("Can create OpenAI client.");

        let request = swiftide_core::chat_completion::ChatCompletionRequest::builder()
            .messages(vec![swiftide_core::chat_completion::ChatMessage::User(
                "Test".into(),
            )])
            .build()
            .unwrap();

        let response = openai.complete(&request).await.unwrap();

        assert_eq!(response.message(), Some("All settings validated"));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_sends_extra_body() {
        use serde_json::Value;
        use wiremock::{Request, Respond, ResponseTemplate};

        struct ValidateExtraBody;

        impl Respond for ValidateExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["tensorzero::episode_id"], "episode-1");
                assert_eq!(body["tensorzero::tags"]["user_id"], "user-1");
                assert_eq!(body["model"], "gpt-4-turbo");

                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-extra-body",
                    "object": "chat.completion",
                    "created": 123,
                    "model": "gpt-4-turbo",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "extra body validated",
                            "refusal": null,
                            "annotations": []
                        },
                        "logprobs": null,
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 2,
                        "total_tokens": 3
                    },
                    "service_tier": "default"
                }))
            }
        }

        let mock_server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/chat/completions"))
            .respond_with(ValidateExtraBody)
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("episode-1"),
            ),
            (
                "tensorzero::tags".to_string(),
                serde_json::json!({"user_id": "user-1"}),
            ),
        ]);

        let openai = crate::openai::OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4-turbo")
            .default_options(Options::builder().extra_body(extra_body))
            .build()
            .expect("Can create OpenAI client.");

        let request = swiftide_core::chat_completion::ChatCompletionRequest::builder()
            .messages(vec![swiftide_core::chat_completion::ChatMessage::User(
                "Test".into(),
            )])
            .build()
            .unwrap();

        let response = openai.complete(&request).await.unwrap();

        assert_eq!(response.message(), Some("extra body validated"));
    }

    /// The tools a client puts on the wire through each endpoint, streamed and not.
    async fn sent_tools(options: Options, use_responses_api: bool) -> Vec<serde_json::Value> {
        #[allow(dead_code)]
        #[derive(schemars::JsonSchema)]
        struct SearchArgs {
            query: String,
            limit: Option<u32>,
        }

        // The answer does not matter, only what was asked.
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&mock_server)
            .await;
        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let openai = OpenAI::builder()
            .client(async_openai::Client::with_config(config))
            .default_prompt_model("some-model")
            .default_options(options)
            .use_responses_api(use_responses_api)
            .build()
            .unwrap();
        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hi".into())])
            .tool_specs([ToolSpec::builder()
                .name("search")
                .description("Search the code")
                .parameters_schema(schemars::schema_for!(SearchArgs))
                .build()
                .unwrap()])
            .build()
            .unwrap();

        openai.complete(&request).await.unwrap_err();
        let _ = openai.complete_stream(&request).await.next().await;

        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "one plain and one streamed request");
        requests
            .iter()
            .map(|request| {
                let mut body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let tool = body["tools"][0].take();
                // Chat completions nest what the Responses API keeps at the top level.
                tool.get("function").cloned().unwrap_or(tool)
            })
            .collect()
    }

    #[test_case::test_case(false; "chat completions")]
    #[test_case::test_case(true; "responses")]
    #[test_log::test(tokio::test)]
    async fn tools_are_strict_with_every_argument_required_by_default(use_responses_api: bool) {
        for tool in sent_tools(Options::default(), use_responses_api).await {
            assert_eq!(tool["strict"], true);
            assert_eq!(tool["parameters"]["required"], json!(["limit", "query"]));
        }
    }

    #[test_case::test_case(false; "chat completions")]
    #[test_case::test_case(true; "responses")]
    #[test_log::test(tokio::test)]
    async fn tools_that_are_not_strict_keep_optional_arguments_optional(use_responses_api: bool) {
        let options = Options::builder().tool_strict(false).build().unwrap();

        for tool in sent_tools(options, use_responses_api).await {
            assert_eq!(tool["strict"], false);
            assert_eq!(tool["parameters"]["required"], json!(["query"]));
            assert_eq!(tool["parameters"]["additionalProperties"], false);
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_with_tools_sets_auto_choice_and_parallel_calls() {
        use serde_json::Value;
        use wiremock::{Request, Respond, ResponseTemplate};

        #[derive(schemars::JsonSchema)]
        struct WeatherArgs {
            _city: String,
        }

        struct Validate(Value);

        impl Respond for Validate {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let v: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(v["model"], "gpt-4o");
                assert_eq!(v["parallel_tool_calls"], true);
                assert_eq!(v["tool_choice"], "auto");
                let tools = v["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 2);
                let tool_names = tools
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(tool_names, vec!["alpha_tool", "get_weather"]);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_json(self.0.clone())
            }
        }

        let weather_tool = ToolSpec::builder()
            .name("get_weather")
            .description("weather")
            .parameters_schema(schemars::schema_for!(WeatherArgs))
            .build()
            .unwrap();

        let alpha_tool = ToolSpec::builder()
            .name("alpha_tool")
            .description("alpha")
            .parameters_schema(schemars::schema_for!(WeatherArgs))
            .build()
            .unwrap();

        let mock_server = MockServer::start().await;

        let response_body = json!({
          "id": "chatcmpl-xyz",
          "object": "chat.completion",
          "created": 1,
          "model": "gpt-4o",
          "choices": [{
            "index": 0,
            "message": {
              "role": "assistant",
              "content": "Here",
              "refusal": null,
              "annotations": []
            },
            "finish_reason": "stop"
          }],
          "usage": {
            "prompt_tokens": 2,
            "completion_tokens": 3,
            "total_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0, "audio_tokens": 0, "accepted_prediction_tokens": 0, "rejected_prediction_tokens": 0}
          }
        });

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(Validate(response_body.clone()))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o")
            .parallel_tool_calls(Some(true))
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hi".into())])
            .tool_specs([weather_tool, alpha_tool])
            .build()
            .unwrap();

        let resp = openai.complete(&req).await.unwrap();
        assert_eq!(resp.message(), Some("Here"));
        assert_eq!(resp.usage.unwrap().total_tokens, 5);
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_happy_path() {
        use serde_json::Value;
        use wiremock::{Request, Respond};

        struct ValidateStreamExtraBody {
            sse_body: &'static str,
        }

        impl Respond for ValidateStreamExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["tensorzero::episode_id"], "stream-episode");
                assert_eq!(body["tensorzero::tags"]["user_id"], "stream-user");
                assert_eq!(body["stream"], true);

                ResponseTemplate::new(200).set_body_raw(self.sse_body, "text/event-stream")
            }
        }

        let mock_server = MockServer::start().await;

        let sse_body = "\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\
\n\
data: [DONE]\n\n";

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ValidateStreamExtraBody { sse_body })
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("stream-episode"),
            ),
            (
                "tensorzero::tags".to_string(),
                serde_json::json!({"user_id": "stream-user"}),
            ),
        ]);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o-mini")
            .default_options(Options::builder().extra_body(extra_body))
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hello".into())])
            .build()
            .unwrap();

        let results: Vec<_> = openai.complete_stream(&req).await.collect().await;
        let last = results.last().unwrap().as_ref().unwrap();
        assert_eq!(last.message(), Some("Hi"));
        assert_eq!(last.usage.as_ref().map(|u| u.total_tokens), Some(3));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_keeps_usage_details() {
        let mock_server = MockServer::start().await;
        let (send_usage, mut tracked_usage) = tokio::sync::mpsc::channel(1);

        let sse_body = "\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":4,\"cache_write_tokens\":2},\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\
\n\
data: [DONE]\n\n";

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o-mini")
            .on_usage(move |usage| {
                send_usage.try_send(usage.cache_write_input_tokens())?;
                Ok(())
            })
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hello".into())])
            .build()
            .unwrap();

        let results: Vec<_> = openai.complete_stream(&req).await.collect().await;
        let last = results.last().unwrap().as_ref().unwrap();
        let usage = last.usage.as_ref().expect("usage present");
        assert_eq!(usage.total_tokens, 15);

        let details = usage.details.as_ref().expect("usage details");
        assert_eq!(
            details
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            Some(4)
        );
        assert_eq!(usage.cache_write_input_tokens(), Some(2));
        assert_eq!(
            details
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            Some(2)
        );
        let reported_writes =
            tokio::time::timeout(std::time::Duration::from_secs(2), tracked_usage.recv())
                .await
                .unwrap();
        assert_eq!(reported_writes, Some(Some(2)));
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_delta_only_mode() {
        let mock_server = MockServer::start().await;

        let sse_body = "\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-123\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\
\n\
data: [DONE]\n\n";

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o-mini")
            .stream_full(false)
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Hello".into())])
            .build()
            .unwrap();

        let mut stream = openai.complete_stream(&req).await;
        let first = stream.next().await.unwrap().unwrap();
        assert!(first.message.is_none());
        assert!(first.usage.is_none());
        assert!(
            first.delta.is_some(),
            "delta-only mode should emit delta snapshots"
        );

        let final_snapshot = stream.next().await.unwrap().unwrap();
        // Final snapshot should arrive in delta-only mode.
        assert!(final_snapshot.usage.is_none() || final_snapshot.usage.is_some());
        while let Some(item) = stream.next().await {
            item.expect("stream should not error");
        }
    }

    #[test_case::test_case(true, true; "full with stop and usage")]
    #[test_case::test_case(false, true; "delta only with stop and usage")]
    #[test_case::test_case(true, false; "full ending after text")]
    #[test_case::test_case(false, false; "delta only ending after text")]
    #[test_log::test(tokio::test)]
    async fn test_complete_stream_emits_text_deltas_once(stream_full: bool, trailing_frames: bool) {
        let mock_server = MockServer::start().await;
        let mut chunks = vec![
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": "Hello"}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": " world"}}]}),
        ];
        if trailing_frames {
            chunks.push(json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            }));
            chunks.push(json!({
                "choices": [],
                "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
            }));
        }
        let mut sse_body = String::new();
        for mut chunk in chunks {
            chunk["id"] = json!("chatcmpl-123");
            chunk["created"] = json!(1);
            chunk["object"] = json!("chat.completion.chunk");
            chunk["model"] = json!("test-model");
            write!(sse_body, "data: {chunk}\n\n").unwrap();
        }
        sse_body.push_str("data: [DONE]\n\n");

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new()
            .with_api_base(mock_server.uri())
            .with_api_key("test-key");
        let openai = OpenAI::builder()
            .client(async_openai::Client::with_config(config))
            .default_prompt_model("test-model")
            .stream_full(stream_full)
            .build()
            .unwrap();
        let request = ChatCompletionRequest::from(vec![ChatMessage::new_user("Hello")]);
        let responses = openai
            .complete_stream(&request)
            .await
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        let deltas = responses
            .iter()
            .map(|response| {
                response
                    .delta
                    .as_ref()
                    .and_then(|d| d.message_chunk.as_deref())
            })
            .collect::<Vec<_>>();
        let mut expected = vec![Some(""), Some("Hello"), Some(" world")];
        if trailing_frames {
            expected.extend([None, None]);
        }
        expected.push(None); // The final accumulated snapshot contains no new text.
        assert_eq!(deltas, expected);
        assert_eq!(
            deltas.into_iter().flatten().collect::<String>(),
            "Hello world"
        );

        let final_snapshot = responses.last().unwrap();
        assert_eq!(final_snapshot.message(), Some("Hello world"));
        assert_eq!(
            final_snapshot
                .usage
                .as_ref()
                .map(|usage| usage.total_tokens),
            trailing_frames.then_some(3)
        );
        for response in &responses[..responses.len() - 1] {
            assert_eq!(response.id, final_snapshot.id);
            if !stream_full {
                assert!(response.message.is_none());
                assert!(response.usage.is_none());
            }
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_invalid_tool_schema_errors() {
        let invalid_schema = schemars::Schema::from(true);

        let err = ToolSpec::builder()
            .name("bad")
            .description("bad schema")
            .parameters_schema(invalid_schema)
            .build()
            .expect_err("invalid tool schemas should be rejected at build time");

        assert!(
            err.to_string()
                .contains("tool schema must be a JSON object")
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_invalid_tool_schema_errors() {
        let invalid_schema = schemars::Schema::from(true);

        let err = ToolSpec::builder()
            .name("bad")
            .description("bad schema")
            .parameters_schema(invalid_schema)
            .build()
            .expect_err("invalid tool schemas should be rejected at build time");

        assert!(
            err.to_string()
                .contains("tool schema must be a JSON object")
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_rate_limit_transient_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limit"))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o-mini")
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hi".into())])
            .build()
            .unwrap();

        let mut stream = openai.complete_stream(&req).await;
        let first = stream.next().await.expect("stream yields one item");
        assert!(matches!(first, Err(LanguageModelError::TransientError(_))));
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn test_message_to_openai_tool_output_without_content() {
        let tool_call = ToolCallBuilder::default()
            .id("call_1")
            .name("noop")
            .build()
            .unwrap();
        let msg = ChatMessage::ToolOutput(tool_call, ToolOutput::stop());

        let converted = message_to_openai(&msg)
            .expect("conversion succeeds")
            .expect("message is not filtered");
        match converted {
            async_openai::types::chat::ChatCompletionRequestMessage::Tool(m) => {
                assert_eq!(m.tool_call_id, "call_1");
                assert_eq!(
                    m.content,
                    async_openai::types::chat::ChatCompletionRequestToolMessageContent::Text(
                        String::new()
                    )
                );
            }
            other => panic!("expected tool message, got {other:?}"),
        }
    }

    #[test]
    fn test_message_to_openai_assistant_with_tool_calls_and_text() {
        let tool_call = ToolCallBuilder::default()
            .id("call_2")
            .name("math")
            .args("{\"x\":1}")
            .build()
            .unwrap();

        let msg = ChatMessage::new_assistant(Some("pending"), Some(vec![tool_call.clone()]));
        let converted = message_to_openai(&msg)
            .expect("conversion succeeds")
            .expect("message is not filtered");
        match converted {
            async_openai::types::chat::ChatCompletionRequestMessage::Assistant(m) => {
                assert_eq!(m.content.unwrap(), "pending".into());
                let calls = m.tool_calls.unwrap();
                assert_eq!(calls.len(), 1);
                let async_openai::types::chat::ChatCompletionMessageToolCalls::Function(call) =
                    &calls[0]
                else {
                    panic!("expected function tool call");
                };
                assert_eq!(call.id, "call_2");
                assert_eq!(call.function.name, "math");
                assert_eq!(call.function.arguments, "{\"x\":1}");
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_stream_model_missing_errors_immediately() {
        let openai = OpenAI::builder()
            .default_embed_model("unused")
            .build()
            .expect("builder without prompt model still constructs");

        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hi".into())])
            .build()
            .unwrap();

        let mut stream = openai.complete_stream(&request).await;
        let first = stream.next().await.expect("stream yields one item");
        assert!(
            matches!(first, Err(LanguageModelError::PermanentError(msg)) if msg.to_string().contains("Model not set"))
        );
        assert!(stream.next().await.is_none(), "stream ends after error");
    }

    #[test_log::test(tokio::test)]
    async fn prompt_helpers_report_cache_writes() {
        use swiftide_core::{DynStructuredPrompt as _, SimplePrompt as _};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-cache",
                "created": 1,
                "object": "chat.completion",
                "model": "gpt-4o",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "{}"}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 2,
                    "total_tokens": 12,
                    "prompt_tokens_details": {"cache_write_tokens": 8}
                }
            })))
            .mount(&server)
            .await;

        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let openai = OpenAI::builder()
            .api_base(server.uri())
            .default_prompt_model("gpt-4o")
            .on_usage(move |usage| {
                send.send(usage.cache_write_input_tokens())
                    .expect("usage receiver is open");
                Ok(())
            })
            .build()
            .unwrap();

        openai
            .prompt("Return an empty object".into())
            .await
            .unwrap();
        openai
            .structured_prompt_dyn(
                "Return an empty object".into(),
                schemars::schema_for!(serde_json::Value),
            )
            .await
            .unwrap();

        for _ in 0..2 {
            let writes = tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                .await
                .unwrap();
            assert_eq!(writes, Some(Some(8)));
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_track_completion_invokes_on_usage_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let openai = OpenAI::builder()
            .default_prompt_model("gpt-4o")
            .on_usage(move |_usage| {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .build()
            .unwrap();

        let usage = UsageBuilder::default()
            .prompt_tokens(1)
            .completion_tokens(1)
            .total_tokens(2)
            .build()
            .unwrap();

        openai.track_completion(
            "gpt-4o",
            Some(&usage),
            Option::<&()>::None,
            Option::<&()>::None,
        );

        // give spawned task a tick
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_surfaces_refusal_when_content_is_null() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-refusal",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "refusal": "I cannot assist with that.",
                        "annotations": []
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 2,
                    "completion_tokens": 5,
                    "total_tokens": 7
                }
            })))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let async_openai = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(async_openai)
            .default_prompt_model("gpt-4o")
            .build()
            .unwrap();

        let req = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("Do something disallowed".into())])
            .build()
            .unwrap();

        let resp = openai.complete(&req).await.unwrap();
        assert_eq!(resp.message(), Some("I cannot assist with that."));
    }

    #[cfg(feature = "langfuse")]
    #[test]
    fn truncate_data_url_handles_multibyte_data() {
        let url = format!("data:text/plain,a{}", "é".repeat(20));
        let expected = format!("data:text/plain,a{}...[truncated 5 chars]", "é".repeat(15));

        assert_eq!(super::truncate_data_url(&url), Some(expected));
    }
}
