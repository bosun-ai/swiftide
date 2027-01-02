use futures_util::{StreamExt as _, stream};

use anyhow::{Context as _, Result};
use async_anthropic::types::{
    ContentBlockDelta, CreateMessagesRequest, CreateMessagesRequestBuilder, Message,
    MessageContent, MessageContentList, MessageRole, MessagesStreamEvent, Text,
    Tool as AnthropicTool, ToolChoice, ToolResult, ToolUse,
};
use async_trait::async_trait;
use swiftide_core::{
    ChatCompletion, ChatCompletionStream,
    chat_completion::{
        ChatCompletionRequest, ChatCompletionResponse, ChatMessage, ChatMessageContentPart,
        ToolCall, ToolOutput, ToolSpec, Usage, errors::LanguageModelError,
    },
};

use super::Anthropic;
use super::tool_schema::AnthropicToolSchema;

#[cfg(feature = "metrics")]
use swiftide_core::metrics::emit_usage;

#[async_trait]
impl ChatCompletion for Anthropic {
    #[tracing::instrument(skip_all, err(level = "warn"))]
    async fn complete(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<ChatCompletionResponse, LanguageModelError> {
        let call = async {
            #[cfg(feature = "metrics")]
            let model = &self.default_options.prompt_model;
            let request = self.build_request(request)?;

            let response = self
                .client
                .messages()
                .create(request)
                .await
                .map_err(LanguageModelError::permanent)?;

            #[cfg(feature = "otel")]
            record_response(&response);
            let mut message = None;
            let mut tool_calls = Vec::new();
            for content in response.content.into_iter().flatten() {
                match content {
                    MessageContent::Text(text) if message.is_none() => {
                        message = Some(text.text);
                    }
                    MessageContent::ToolUse(tool) => tool_calls.push(
                        ToolCall::builder()
                            .id(tool.id)
                            .name(tool.name)
                            .args(tool.input.to_string())
                            .build()
                            .expect("infallible"),
                    ),
                    _ => {}
                }
            }

            let usage = response.usage.map(|usage| {
                let prompt_tokens = usage.input_tokens.unwrap_or_default();
                let completion_tokens = usage.output_tokens.unwrap_or_default();
                Usage {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens: prompt_tokens + completion_tokens,
                    details: None,
                }
            });

            if let Some(usage) = &usage {
                #[cfg(feature = "otel")]
                swiftide_otel::telemetry::record_usage(usage);
                #[cfg(feature = "metrics")]
                emit_usage(
                    model,
                    usage.prompt_tokens.into(),
                    usage.completion_tokens.into(),
                    usage.total_tokens.into(),
                    self.metric_metadata.as_ref(),
                );

                if let Some(callback) = &self.on_usage {
                    callback(usage).await?;
                }
            }

            Ok(ChatCompletionResponse {
                message,
                tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
                usage,
                ..Default::default()
            })
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::chat(
            "anthropic",
            Some(self.default_options.prompt_model.as_str()),
            request,
            call,
        );
        call.await
    }

    #[tracing::instrument(skip_all)]
    async fn complete_stream(&self, request: &ChatCompletionRequest<'_>) -> ChatCompletionStream {
        #[cfg(feature = "otel")]
        let span = swiftide_otel::telemetry::model_span(
            "anthropic",
            Some(self.default_options.prompt_model.as_str()),
            None,
            true,
        );
        let call = async {
            #[cfg(feature = "metrics")]
            let model = &self.default_options.prompt_model;
            let request = match self.build_request(request) {
                Ok(request) => request,
                Err(e) => {
                    return e.into();
                }
            };

            let source = self.client.messages().create_stream(request).await;
            #[cfg(feature = "metrics")]
            let model = model.clone();
            #[cfg(feature = "metrics")]
            let metric_metadata = self.metric_metadata.clone();
            let on_usage = self.on_usage.clone();

            let report_usage = move |response: &ChatCompletionResponse| {
                if let Some(usage) = &response.usage {
                    if let Some(callback) = on_usage {
                        let usage = usage.clone();
                        tokio::spawn(async move {
                            if let Err(error) = callback(&usage).await {
                                tracing::error!(%error, "Error in on_usage callback");
                            }
                        });
                    }

                    #[cfg(feature = "metrics")]
                    emit_usage(
                        &model,
                        usage.prompt_tokens.into(),
                        usage.completion_tokens.into(),
                        usage.total_tokens.into(),
                        metric_metadata.as_ref(),
                    );
                }
            };

            stream::unfold(
                Some((source, ChatCompletionResponse::default(), report_usage)),
                |state| async move {
                    let (mut source, mut response, report_usage) = state?;
                    if let Some(event) = source.next().await {
                        let snapshot = event
                            .map(|chunk| {
                                append_delta_from_chunk(&chunk, &mut response);
                                response.clone()
                            })
                            .map_err(LanguageModelError::permanent);
                        Some((snapshot, Some((source, response, report_usage))))
                    } else {
                        report_usage(&response);
                        Some((Ok(response), None))
                    }
                },
            )
            .fuse()
            .boxed()
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::stream(span, call);
        call.await
    }
}

fn append_delta_from_chunk(chunk: &MessagesStreamEvent, response: &mut ChatCompletionResponse) {
    match chunk {
        MessagesStreamEvent::ContentBlockStart {
            index,
            content_block: MessageContent::ToolUse(tool_use),
        } => {
            response.append_tool_call_delta(*index, Some(&tool_use.id), Some(&tool_use.name), None);
            #[cfg(feature = "otel")]
            if !tool_use.name.is_empty() {
                swiftide_otel::telemetry::received_chunk();
            }
        }
        MessagesStreamEvent::ContentBlockStart {
            content_block: MessageContent::Text(text),
            ..
        } => {
            response.append_message_delta(Some(&text.text));
            #[cfg(feature = "otel")]
            if !text.text.is_empty() {
                swiftide_otel::telemetry::received_chunk();
            }
        }
        MessagesStreamEvent::ContentBlockDelta {
            delta: ContentBlockDelta::TextDelta { text },
            ..
        } => {
            response.append_message_delta(Some(text));
            #[cfg(feature = "otel")]
            if !text.is_empty() {
                swiftide_otel::telemetry::received_chunk();
            }
        }
        MessagesStreamEvent::ContentBlockDelta {
            index,
            delta: ContentBlockDelta::InputJsonDelta { partial_json },
        } => {
            response.append_tool_call_delta(*index, None, None, Some(partial_json));
            #[cfg(feature = "otel")]
            if !partial_json.is_empty() {
                swiftide_otel::telemetry::received_chunk();
            }
        }
        MessagesStreamEvent::MessageDelta {
            usage: Some(usage), ..
        } => merge_cumulative_usage(response, usage),
        MessagesStreamEvent::MessageStart { message, usage } => {
            #[cfg(feature = "otel")]
            swiftide_otel::telemetry::current_model()
                .record("gen_ai.response.id", &message.id)
                .record("gen_ai.response.model", &message.model);
            if let Some(usage) = usage {
                merge_cumulative_usage(response, usage);
            }
            if let Some(message_usage) = &message.usage {
                merge_cumulative_usage(response, message_usage);
            }
        }
        _ => {}
    }
}

/// Anthropic reports usage cumulatively: `message_start` carries the input tokens and the first
/// output tokens, and the `usage` of `message_delta` is the running total, not an increment. Only
/// add what has not been counted yet so the usage is not inflated.
fn merge_cumulative_usage(
    lock: &mut ChatCompletionResponse,
    usage: &async_anthropic::types::Usage,
) {
    let (counted_input, counted_output) = lock
        .usage
        .as_ref()
        .map_or((0, 0), |u| (u.prompt_tokens, u.completion_tokens));

    let input_tokens = usage
        .input_tokens
        .unwrap_or_default()
        .saturating_sub(counted_input);
    let output_tokens = usage
        .output_tokens
        .unwrap_or_default()
        .saturating_sub(counted_output);

    if input_tokens > 0 || output_tokens > 0 || lock.usage.is_none() {
        lock.append_usage_delta(input_tokens, output_tokens, input_tokens + output_tokens);
    }
}

impl Anthropic {
    fn build_request(
        &self,
        request: &ChatCompletionRequest<'_>,
    ) -> Result<CreateMessagesRequest, LanguageModelError> {
        let mut system = None;
        let messages = request.messages().iter().filter(|&message| match message {
            ChatMessage::System(text) if system.is_none() => {
                system = Some(text.as_str());
                false
            }
            _ => true,
        });
        let messages = messages_to_anthropic(messages)?;

        let mut anthropic_request = CreateMessagesRequestBuilder::default();
        anthropic_request
            .model(&self.default_options.prompt_model)
            .messages(messages);

        if let Some(system) = system {
            anthropic_request.system(system);
        }

        if !request.tools_spec().is_empty() {
            anthropic_request
                .tools(
                    request
                        .tools_spec()
                        .iter()
                        .map(tools_to_anthropic)
                        .collect::<Result<Vec<_>>>()?,
                )
                .tool_choice(ToolChoice::Auto);
        }

        let request = anthropic_request
            .build()
            .map_err(LanguageModelError::permanent)?;
        #[cfg(feature = "otel")]
        record_request(&request);
        Ok(request)
    }
}

#[cfg(feature = "otel")]
pub(super) fn record_request(request: &CreateMessagesRequest) {
    tracing::Span::current()
        .record("gen_ai.request.max_tokens", request.max_tokens)
        .record("gen_ai.request.top_k", request.top_k)
        .record("gen_ai.request.top_p", request.top_p)
        .record("gen_ai.request.temperature", request.temperature);
}

#[cfg(feature = "otel")]
pub(super) fn record_response(response: &async_anthropic::types::CreateMessagesResponse) {
    tracing::Span::current()
        .record("gen_ai.response.id", response.id.as_deref())
        .record("gen_ai.response.model", response.model.as_deref());
}

fn messages_to_anthropic<'a>(
    messages: impl Iterator<Item = &'a ChatMessage>,
) -> Result<Vec<Message>> {
    let mut anthropic_messages = Vec::with_capacity(messages.size_hint().1.unwrap_or_default());
    let mut messages = messages.peekable();

    while let Some(message) = messages.next() {
        match message {
            ChatMessage::ToolOutput(tool_call, tool_output) => {
                let mut content = vec![tool_result_to_anthropic(tool_call, tool_output).into()];

                while let Some(ChatMessage::ToolOutput(tool_call, tool_output)) = messages.peek() {
                    content.push(tool_result_to_anthropic(tool_call, tool_output).into());
                    messages.next();
                }

                anthropic_messages.push(Message {
                    role: MessageRole::User,
                    content: MessageContentList(content),
                });
            }
            _ => {
                if let Some(message) = message_to_anthropic(message)? {
                    anthropic_messages.push(message);
                }
            }
        }
    }

    Ok(anthropic_messages)
}

fn tool_result_to_anthropic(tool_call: &ToolCall, tool_output: &ToolOutput) -> ToolResult {
    ToolResult {
        tool_use_id: tool_call.id().to_owned(),
        content: Some(tool_output.content().unwrap_or("Success").to_owned()),
        ..Default::default()
    }
}

fn message_to_anthropic(message: &ChatMessage) -> Result<Option<Message>> {
    let mut role = MessageRole::User;

    let content = match message {
        ChatMessage::ToolOutput(tool_call, tool_output) => {
            tool_result_to_anthropic(tool_call, tool_output).into()
        }
        ChatMessage::Summary(text) | ChatMessage::System(text) | ChatMessage::User(text) => {
            text.as_str().into()
        }
        ChatMessage::UserWithParts(parts) => {
            let mut text_parts = Vec::with_capacity(parts.len());
            for part in parts {
                let ChatMessageContentPart::Text { text } = part else {
                    anyhow::bail!("Anthropic chat completions only support text message parts");
                };
                text_parts.push(text.as_str());
            }
            Text {
                text: text_parts.join(" "),
            }
            .into()
        }
        ChatMessage::Assistant(content, tool_calls) => {
            role = MessageRole::Assistant;

            let mut content_list: Vec<MessageContent> = Vec::new();

            if let Some(content) = content.as_deref() {
                content_list.push(content.into());
            }

            content_list.extend(tool_calls.iter().flatten().map(|tool_call| {
                MessageContent::ToolUse(ToolUse {
                    id: tool_call.id().to_owned(),
                    name: tool_call.name().to_owned(),
                    // Anthropic rejects a null input; a call without arguments streams as ""
                    input: tool_call
                        .args()
                        .and_then(|args| args.parse().ok())
                        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
                })
            }));

            if content_list.is_empty() {
                return Ok(None);
            }

            MessageContentList(content_list)
        }
        ChatMessage::Reasoning(_) => return Ok(None),
    };

    Ok(Some(Message { role, content }))
}

fn tools_to_anthropic(spec: &ToolSpec) -> Result<AnthropicTool> {
    let input_schema = AnthropicToolSchema::try_from(spec)
        .context("tool schema must be Anthropic compatible")?
        .into_value();

    Ok(AnthropicTool::Custom {
        name: spec.name.clone(),
        description: Some(spec.description.clone()),
        input_schema,
    })
}

#[cfg(test)]
mod tests {

    use super::*;
    use futures_util::TryStreamExt as _;
    use schemars::{JsonSchema, schema_for};
    use serde_json::{Value, json};
    use swiftide_core::{
        AgentContext, Tool,
        chat_completion::{ChatCompletionRequest, ChatMessage},
    };
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, method, path},
    };

    #[derive(Clone)]
    struct FakeTool();

    #[derive(Clone)]
    struct AlphaTool();

    #[derive(JsonSchema, serde::Serialize, serde::Deserialize)]
    struct LocationArgs {
        #[schemars(description = "City or region to retrieve weather for")]
        location: String,
    }

    #[derive(JsonSchema, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NestedCommentArgs {
        request: NestedCommentRequest,
    }

    #[derive(JsonSchema, serde::Serialize, serde::Deserialize)]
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

    #[async_trait]
    impl Tool for FakeTool {
        async fn invoke(
            &self,
            _agent_context: &dyn AgentContext,
            _tool_call: &ToolCall,
        ) -> std::result::Result<
            swiftide_core::chat_completion::ToolOutput,
            swiftide_core::chat_completion::errors::ToolError,
        > {
            todo!()
        }

        fn name(&self) -> std::borrow::Cow<'_, str> {
            "get_weather".into()
        }

        fn tool_spec(&self) -> ToolSpec {
            ToolSpec::builder()
                .description("Gets the weather")
                .name("get_weather")
                .parameters_schema(schema_for!(LocationArgs))
                .build()
                .unwrap()
        }
    }

    #[async_trait]
    impl Tool for AlphaTool {
        async fn invoke(
            &self,
            _agent_context: &dyn AgentContext,
            _tool_call: &ToolCall,
        ) -> std::result::Result<
            swiftide_core::chat_completion::ToolOutput,
            swiftide_core::chat_completion::errors::ToolError,
        > {
            todo!()
        }

        fn name(&self) -> std::borrow::Cow<'_, str> {
            "alpha_tool".into()
        }

        fn tool_spec(&self) -> ToolSpec {
            ToolSpec::builder()
                .name("alpha_tool")
                .description("Alpha tool")
                .parameters_schema(schemars::schema_for!(LocationArgs))
                .build()
                .unwrap()
        }
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_without_tools() {
        // Start a wiremock server
        let mock_server = MockServer::start().await;

        // Create a mock response
        let mock_response = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "mocked response"}]
        }));

        // Mock the expected endpoint
        Mock::given(method("POST"))
            .and(path("/v1/messages")) // Adjust path to match expected endpoint
            .respond_with(mock_response)
            .mount(&mock_server)
            .await;

        let client = async_anthropic::Client::builder()
            .base_url(mock_server.uri())
            .build()
            .unwrap();

        // Build an Anthropic client with the mock server's URL
        let mut client_builder = Anthropic::builder();
        client_builder.client(client);
        let client = client_builder.build().unwrap();

        // Prepare a sample request
        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hello".into())])
            .build()
            .unwrap();

        // Call the complete method
        let result = client.complete(&request).await.unwrap();

        // Assert the result
        assert_eq!(result.message, Some("mocked response".into()));
        assert!(result.tool_calls.is_none());
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_with_tools() {
        // Start a wiremock server
        let mock_server = MockServer::start().await;

        // Create a mock response
        let mock_response = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg_016zKNb88WhhgBQXhSaQf1rs",
            "content": [
            {
                "type": "text",
                "text": "I'll check the current weather in San Francisco, CA for you."
            },
            {
                "type": "tool_use",
                "id": "toolu_01E1yxpxXU4hBgCMLzPL1FuR",
                "input": {
                "location": "San Francisco, CA"
                },
                "name": "get_weather"
            }
            ],
            "model": "claude-3-5-sonnet-20241022",
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {
            "input_tokens": 403,
            "output_tokens": 71
            }
        }));

        // Mock the expected endpoint
        Mock::given(method("POST"))
            .and(path("/v1/messages")) // Adjust path to match expected endpoint
            .respond_with(mock_response)
            .mount(&mock_server)
            .await;

        let client = async_anthropic::Client::builder()
            .base_url(mock_server.uri())
            .build()
            .unwrap();

        // Build an Anthropic client with the mock server's URL
        let mut client_builder = Anthropic::builder();
        client_builder.client(client);
        let client = client_builder.build().unwrap();

        // Prepare a sample request
        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hello".into())])
            .tool_specs([FakeTool().tool_spec()])
            .build()
            .unwrap();

        // Call the complete method
        let result = client.complete(&request).await.unwrap();

        // Assert the result
        assert_eq!(
            result.message,
            Some("I'll check the current weather in San Francisco, CA for you.".into())
        );
        assert!(result.tool_calls.is_some());

        let Some(tool_call) = result.tool_calls.as_deref().and_then(|calls| calls.first()) else {
            panic!("No tool call found")
        };
        assert_eq!(tool_call.name(), "get_weather");
        assert_eq!(
            tool_call.args(),
            Some(
                json!({"location": "San Francisco, CA"})
                    .to_string()
                    .as_str()
            )
        );
    }

    #[test]
    fn test_build_request_orders_tools_deterministically() {
        let client = Anthropic::builder().build().unwrap();

        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hello".into())])
            .tool_specs([FakeTool().tool_spec(), AlphaTool().tool_spec()])
            .build()
            .unwrap();

        let built = client.build_request(&request).unwrap();
        let tool_names = built
            .tools
            .expect("tools present")
            .into_iter()
            .map(|tool| {
                let AnthropicTool::Custom { name, .. } = tool else {
                    panic!("expected a custom tool");
                };
                name
            })
            .collect::<Vec<_>>();

        assert_eq!(tool_names, vec!["alpha_tool", "get_weather"]);
    }

    #[test_log::test(tokio::test)]
    async fn test_complete_with_system_prompt() {
        // Start a wiremock server
        let mock_server = MockServer::start().await;

        // Create a mock response
        let mock_response = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "content": [{"type": "text", "text": "Response with system prompt"}],
            "usage": {
                "input_tokens": 19,
                "output_tokens": 10,
            }
        }));

        // Mock the expected endpoint
        Mock::given(method("POST"))
            .and(path("/v1/messages")) // Adjust path to match expected endpoint
            .and(body_partial_json(json!({
                "system": "System message",
                "messages":[{"role":"user","content":[{"type":"text","text":"Hello"}]}]
            })))
            .respond_with(mock_response)
            .mount(&mock_server)
            .await;

        let client = async_anthropic::Client::builder()
            .base_url(mock_server.uri())
            .build()
            .unwrap();

        // Build an Anthropic client with the mock server's URL
        let mut client_builder = Anthropic::builder();
        client_builder.client(client);
        let client = client_builder.build().unwrap();

        // Prepare a sample request with a system message
        let request = ChatCompletionRequest::builder()
            .messages(vec![
                ChatMessage::System("System message".into()),
                ChatMessage::User("Hello".into()),
            ])
            .build()
            .unwrap();

        // Call the complete method
        let response = client.complete(&request).await.unwrap();

        // Assert the result
        assert_eq!(response.message, Some("Response with system prompt".into()));

        let usage = response.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 19);
        assert_eq!(usage.completion_tokens, 10);
        assert_eq!(usage.total_tokens, 29);
    }

    #[test]
    fn test_tools_to_anthropic() {
        let tool_spec = ToolSpec::builder()
            .description("Gets the weather")
            .name("get_weather")
            .parameters_schema(schema_for!(LocationArgs))
            .build()
            .unwrap();

        let result = tools_to_anthropic(&tool_spec).unwrap();
        let expected_schema = tool_spec.strict_parameters_schema().unwrap().into_json();
        assert_eq!(
            expected_schema["properties"]["location"]["description"],
            json!("City or region to retrieve weather for")
        );

        let expected = json!({
            "type": "custom",
            "name": "get_weather",
            "description": "Gets the weather",
            "input_schema": expected_schema,
        });

        assert_eq!(serde_json::to_value(result).unwrap(), expected);
    }

    #[test]
    fn test_tools_to_anthropic_preserves_optional_nested_fields() {
        let tool_spec = ToolSpec::builder()
            .description("Creates a comment")
            .name("create_comment")
            .parameters_schema(schema_for!(NestedCommentArgs))
            .build()
            .unwrap();

        let AnthropicTool::Custom { input_schema, .. } = tools_to_anthropic(&tool_spec).unwrap()
        else {
            panic!("expected a custom tool");
        };

        assert_eq!(
            input_schema.get("type"),
            Some(&Value::String("object".into()))
        );
        assert_eq!(
            input_schema.get("required"),
            Some(&Value::Array(vec![Value::String("request".into())]))
        );

        let nested_ref = input_schema["properties"]["request"]["$ref"]
            .as_str()
            .expect("nested request should be referenced");
        let nested_name = nested_ref
            .rsplit('/')
            .next()
            .expect("nested request ref name");
        assert!(input_schema["$defs"][nested_name].get("required").is_none());
    }

    #[test]
    fn test_build_request_groups_tool_outputs_after_extracting_system_prompt() {
        let first_tool = ToolCall::builder()
            .id("tool_1")
            .name("shell_command")
            .args("{\"cmd\":\"pwd\"}")
            .build()
            .unwrap();
        let second_tool = ToolCall::builder()
            .id("tool_2")
            .name("git")
            .args("{\"command\":\"status\"}")
            .build()
            .unwrap();

        let messages = [
            ChatMessage::Assistant(None, Some(vec![first_tool.clone(), second_tool.clone()])),
            ChatMessage::new_tool_output(first_tool, ToolOutput::Text("pwd output".to_string())),
            ChatMessage::System("system prompt".to_owned()),
            ChatMessage::new_tool_output(second_tool, ToolOutput::Text("git output".to_string())),
        ];
        let request = ChatCompletionRequest::from(messages.as_slice());

        let client = Anthropic::builder().build().unwrap();
        let built = client.build_request(&request).unwrap();

        assert_eq!(built.system.as_deref(), Some("system prompt"));
        assert_eq!(built.messages.len(), 2);
        assert_eq!(built.messages[1].content.len(), 2);
    }

    #[test]
    fn test_build_request_sends_empty_object_for_tool_call_without_args() {
        // A streamed tool call without arguments ends with an empty `partial_json`
        let mut response = ChatCompletionResponse::default();
        append_delta_from_chunk(
            &MessagesStreamEvent::ContentBlockStart {
                index: 0,
                content_block: MessageContent::ToolUse(ToolUse {
                    id: "tool_1".into(),
                    name: "list_files".into(),
                    input: json!({}),
                }),
            },
            &mut response,
        );
        append_delta_from_chunk(
            &MessagesStreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::InputJsonDelta {
                    partial_json: String::new(),
                },
            },
            &mut response,
        );
        let streamed = response.tool_calls.expect("tool call").remove(0);
        let without_args = ToolCall::builder()
            .id("tool_2")
            .name("list_files")
            .build()
            .unwrap();

        let messages = [
            ChatMessage::User("hello".into()),
            ChatMessage::Assistant(None, Some(vec![streamed, without_args])),
        ];
        let request = ChatCompletionRequest::from(messages.as_slice());

        let client = Anthropic::builder().build().unwrap();
        let built = client.build_request(&request).unwrap();

        let body = serde_json::to_value(&built).unwrap();
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0]["input"], json!({}));
        assert_eq!(content[1]["input"], json!({}));
    }

    #[tokio::test]
    async fn test_streaming_text_with_thinking_events() {
        let server = MockServer::start().await;
        let events = indoc::indoc! {r#"
            event: content_block_start
            data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"model reasoning"}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signature"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":0}

            event: content_block_start
            data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

            event: content_block_delta
            data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"visible response"}}

            event: content_block_stop
            data: {"type":"content_block_stop","index":1}

            event: message_delta
            data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":10,"output_tokens":2}}

            event: message_stop
            data: {"type":"message_stop"}

        "#};
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_partial_json(json!({"stream": true})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(events, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;

        let (usage_sender, mut usage_receiver) = tokio::sync::mpsc::unbounded_channel();
        let client = Anthropic::builder()
            .client(
                async_anthropic::Client::builder()
                    .base_url(server.uri())
                    .build()
                    .unwrap(),
            )
            .on_usage(move |usage| {
                usage_sender.send(usage.total_tokens)?;
                Ok(())
            })
            .build()
            .unwrap();
        let request = ChatCompletionRequest::builder()
            .messages(vec![ChatMessage::User("hello".into())])
            .build()
            .unwrap();

        let responses: Vec<_> = client
            .complete_stream(&request)
            .await
            .try_collect()
            .await
            .unwrap();
        let final_response = responses.last().unwrap();
        assert_eq!(final_response.message(), Some("visible response"));
        assert_eq!(final_response.usage.as_ref().unwrap().total_tokens, 12);
        assert!(
            responses
                .iter()
                .all(|response| response.id == final_response.id)
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), usage_receiver.recv())
                .await
                .unwrap(),
            Some(12),
        );
    }

    #[test]
    fn test_streaming_usage_is_not_double_counted() {
        let mut response = ChatCompletionResponse::default();

        let start = MessagesStreamEvent::MessageStart {
            message: async_anthropic::types::MessageStart {
                id: "msg_1".into(),
                model: "claude".into(),
                role: "assistant".into(),
                content: vec![],
                stop_reason: None,
                stop_sequence: None,
                usage: Some(async_anthropic::types::Usage {
                    input_tokens: Some(25),
                    output_tokens: Some(1),
                    ..Default::default()
                }),
            },
            usage: None,
        };
        append_delta_from_chunk(&start, &mut response);

        // `message_delta` usage is cumulative, so it already includes the tokens from the start
        let delta = |input_tokens, output_tokens| MessagesStreamEvent::MessageDelta {
            delta: async_anthropic::types::MessageDelta {
                stop_reason: None,
                stop_sequence: None,
            },
            usage: Some(async_anthropic::types::Usage {
                input_tokens,
                output_tokens: Some(output_tokens),
                ..Default::default()
            }),
        };
        append_delta_from_chunk(&delta(Some(25), 15), &mut response);
        append_delta_from_chunk(&delta(None, 15), &mut response);

        let usage = response.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 25);
        assert_eq!(usage.completion_tokens, 15);
        assert_eq!(usage.total_tokens, 40);
    }
}
