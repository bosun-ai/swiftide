//! This module provides an implementation of the `StructuredPrompt` trait for the `OpenAI` struct.
//!
//! Unlike the other traits, `StructuredPrompt` is *not* dyn safe.
//!
//! Use `DynStructuredPrompt` if you need dyn dispatch. For custom implementations, if you
//! implement `DynStructuredPrompt`, you get `StructuredPrompt` for free.

use async_openai::types::{
    chat::{ChatCompletionRequestUserMessageArgs, CreateChatCompletionResponse},
    responses::{ResponseFormat, ResponseFormatJsonSchema},
};
use async_trait::async_trait;
use schemars::Schema;
use swiftide_core::{
    DynStructuredPrompt,
    chat_completion::{Usage, errors::LanguageModelError},
    prompt::Prompt,
};

use async_openai::types::responses::{OutputItem, OutputMessageContent, Response};

use super::responses_api::{
    build_responses_request_from_prompt_with_schema, response_to_chat_completion,
};
use super::{GenericOpenAI, openai_error_to_language_model_error, request_body_with_extra_body};
use anyhow::{Context as _, Result};

/// The `StructuredPrompt` trait defines a method for sending a prompt to an AI model and receiving
/// a response.
#[async_trait]
impl<
    C: async_openai::config::Config
        + std::default::Default
        + Sync
        + Send
        + std::fmt::Debug
        + Clone
        + 'static,
> DynStructuredPrompt for GenericOpenAI<C>
{
    /// Sends a prompt to the `OpenAI` API and returns the response content.
    ///
    /// # Parameters
    /// - `prompt`: A string slice that holds the prompt to be sent to the `OpenAI` API.
    ///
    /// # Returns
    /// - `Result<String>`: On success, returns the content of the response as a `String`. On
    ///   failure, returns an error wrapped in a `Result`.
    ///
    /// # Errors
    /// - Returns an error if the model is not set in the default options.
    /// - Returns an error if the request to the `OpenAI` API fails.
    /// - Returns an error if the response does not contain the expected content.
    #[cfg_attr(
        not(feature = "langfuse"),
        tracing::instrument(skip_all, err(level = "warn"))
    )]
    #[cfg_attr(
        feature = "langfuse",
        tracing::instrument(skip_all, err(level = "warn"), fields(langfuse.type = "GENERATION"))
    )]
    async fn structured_prompt_dyn(
        &self,
        prompt: Prompt,
        schema: Schema,
    ) -> Result<serde_json::Value, LanguageModelError> {
        #[cfg(feature = "otel")]
        let span = swiftide_otel::telemetry::model_span(
            super::provider_name::<C>(),
            self.default_options.request_model(),
            None,
            false,
        );
        #[cfg(feature = "otel")]
        span.record("gen_ai.prompt.name", prompt.template_name());
        let call = async {
            if self.is_responses_api_enabled() {
                return self
                    .structured_prompt_via_responses_api(prompt, schema)
                    .await;
            }

            // Retrieve the model from the default options, returning an error if not set.
            let model = self
                .default_options
                .prompt_model
                .as_ref()
                .ok_or_else(|| LanguageModelError::PermanentError("Model not set".into()))?;

            let schema_value =
                serde_json::to_value(&schema).context("Failed to get schema as value")?;
            let response_format = ResponseFormat::JsonSchema {
                json_schema: ResponseFormatJsonSchema {
                    description: None,
                    name: "structured_prompt".into(),
                    schema: schema_value,
                    strict: Some(true),
                },
            };

            // Build the request to be sent to the OpenAI API.
            let request = self
                .chat_completion_request_defaults()
                .model(model)
                .response_format(response_format)
                .messages(vec![
                    ChatCompletionRequestUserMessageArgs::default()
                        .content(prompt.render()?)
                        .build()
                        .map_err(LanguageModelError::permanent)?
                        .into(),
                ])
                .build()
                .map_err(LanguageModelError::permanent)?;

            // Send the request to the OpenAI API and await the response.
            let body = request_body_with_extra_body(&request, &self.default_options.extra_body)?;
            let response: CreateChatCompletionResponse = self
                .client
                .chat()
                .create_byot(body)
                .await
                .map_err(openai_error_to_language_model_error)?;
            #[cfg(feature = "otel")]
            super::record_response(&response);

            let usage = response.usage.as_ref().map(Usage::from);

            self.track_completion(model, usage.as_ref(), Some(&request), Some(&response));

            let message = match response.choices.first() {
                Some(choice) => match (
                    choice.message.content.as_deref(),
                    choice.message.refusal.as_deref(),
                ) {
                    (Some(content), _) if !content.is_empty() => content.to_owned(),
                    (_, Some(refusal)) if !refusal.is_empty() => {
                        return Err(LanguageModelError::PermanentError(
                            format!("Model refused request: {refusal}").into(),
                        ));
                    }
                    (Some(content), _) => content.to_owned(),
                    _ => {
                        return Err(LanguageModelError::PermanentError(
                            "Expected content in response".into(),
                        ));
                    }
                },
                None => {
                    return Err(LanguageModelError::PermanentError(
                        "Expected content in response".into(),
                    ));
                }
            };

            let parsed = serde_json::from_str(&message)
                .with_context(|| format!("Failed to parse response\n {message}"))?;

            // Extract and return the content of the response, returning an error if not found.
            Ok(parsed)
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::request(span, call);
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
    async fn structured_prompt_via_responses_api(
        &self,
        prompt: Prompt,
        schema: Schema,
    ) -> Result<serde_json::Value, LanguageModelError> {
        let prompt_text = prompt.render().map_err(LanguageModelError::permanent)?;
        let model = self
            .default_options
            .prompt_model
            .as_ref()
            .ok_or_else(|| LanguageModelError::PermanentError("Model not set".into()))?;

        let schema_value = serde_json::to_value(&schema)
            .context("Failed to get schema as value")
            .map_err(LanguageModelError::permanent)?;

        let create_request =
            build_responses_request_from_prompt_with_schema(self, prompt_text, schema_value)?;

        let body = request_body_with_extra_body(&create_request, &self.default_options.extra_body)?;
        let response: Response = self
            .client
            .responses()
            .create_byot(body)
            .await
            .map_err(openai_error_to_language_model_error)?;

        let refusal = response
            .output
            .iter()
            .filter_map(|item| match item {
                OutputItem::Message(message) => Some(&message.content),
                _ => None,
            })
            .flatten()
            .find_map(|part| match part {
                OutputMessageContent::Refusal(part) if !part.refusal.is_empty() => {
                    Some(part.refusal.clone())
                }
                _ => None,
            });

        let mut completion = response_to_chat_completion(response)?;

        self.track_completion(
            model,
            completion.usage.as_ref(),
            Some(&create_request),
            Some(&completion),
        );

        if let Some(refusal) = refusal {
            return Err(LanguageModelError::PermanentError(
                format!("Model refused request: {refusal}").into(),
            ));
        }

        let message = completion.message.take().ok_or_else(|| {
            LanguageModelError::PermanentError("Expected content in response".into())
        })?;

        let parsed = serde_json::from_str(&message)
            .with_context(|| format!("Failed to parse response\n {message}"))
            .map_err(LanguageModelError::permanent)?;

        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use crate::openai::{self, OpenAI};
    use swiftide_core::StructuredPrompt;

    use super::*;
    use async_openai::Client;
    use async_openai::config::OpenAIConfig;
    use schemars::{JsonSchema, schema_for};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, Request, Respond, ResponseTemplate,
        matchers::{method, path},
    };

    #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
    struct SimpleOutput {
        answer: String,
    }

    async fn setup_client() -> (MockServer, OpenAI) {
        // Start the Wiremock server
        let mock_server = MockServer::start().await;

        // Prepare the response the mock should return
        let assistant_msg = serde_json::json!({
            "role": "assistant",
            "content": serde_json::to_string(&SimpleOutput {
                answer: "42".to_owned()
            }).unwrap(),
        });

        let body = serde_json::json!({
          "id": "chatcmpl-B9MBs8CjcvOU2jLn4n570S5qMJKcT",
          "object": "chat.completion",
          "created": 123,
          "model": "gpt-4.1-2025-04-14",
          "choices": [
            {
              "index": 0,
              "message": assistant_msg,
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
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&mock_server)
            .await;

        // Point our client at the mock server
        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        // Construct the GenericOpenAI instance
        let opts = openai::Options {
            prompt_model: Some("gpt-4".to_string()),
            ..openai::Options::default()
        };
        (
            mock_server,
            OpenAI::builder()
                .client(client)
                .default_options(opts)
                .build()
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn test_structured_prompt_with_wiremock() {
        let (_guard, ai) = setup_client().await;
        // Call structured_prompt
        let result: serde_json::Value = ai.structured_prompt("test".into()).await.unwrap();
        dbg!(&result);

        // Assert
        assert_eq!(
            serde_json::from_value::<SimpleOutput>(result).unwrap(),
            SimpleOutput {
                answer: "42".into()
            }
        );
    }

    #[tokio::test]
    async fn test_structured_prompt_with_wiremock_as_box() {
        let (_guard, ai) = setup_client().await;
        // Call structured_prompt
        let ai: Box<dyn DynStructuredPrompt> = Box::new(ai);
        let result: serde_json::Value = ai
            .structured_prompt_dyn("test".into(), schema_for!(SimpleOutput))
            .await
            .unwrap();
        dbg!(&result);

        // Assert
        assert_eq!(
            serde_json::from_value::<SimpleOutput>(result).unwrap(),
            SimpleOutput {
                answer: "42".into()
            }
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_via_responses_api() {
        let mock_server = MockServer::start().await;

        let response_body = json!({
            "created_at": 0,
            "id": "resp",
            "model": "gpt-4.1-mini",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "id": "msg",
                    "role": "assistant",
                    "status": "completed",
                    "content": [
                        {"type": "output_text", "text": serde_json::to_string(&SimpleOutput { answer: "structured".into() }).unwrap(), "annotations": []}
                    ]
                }
            ],
            "usage": {
                "input_tokens": 10,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 4,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 14
            }
        });

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .build()
            .unwrap();

        let schema = schema_for!(SimpleOutput);
        let result = openai
            .structured_prompt_dyn("Render".into(), schema)
            .await
            .unwrap();

        assert_eq!(
            serde_json::from_value::<SimpleOutput>(result).unwrap(),
            SimpleOutput {
                answer: "structured".into(),
            }
        );
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_via_responses_api_invalid_json_errors() {
        let mock_server = MockServer::start().await;

        let bad_response = json!({
            "created_at": 0,
            "id": "resp",
            "model": "gpt-4.1-mini",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "id": "msg",
                    "role": "assistant",
                    "status": "completed",
                    "content": [
                        {"type": "output_text", "text": "not json", "annotations": []}
                    ]
                }
            ]
        });

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(bad_response))
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .build()
            .unwrap();

        let schema = schema_for!(SimpleOutput);
        let err = openai
            .structured_prompt_dyn("Render".into(), schema)
            .await
            .unwrap_err();

        assert!(matches!(err, LanguageModelError::PermanentError(_)));
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_sends_extra_body() {
        struct ValidateExtraBody;

        impl Respond for ValidateExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["think"], false);
                assert_eq!(body["tensorzero::episode_id"], "episode-1");
                assert_eq!(body["model"], "gpt-4.1-mini");

                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "chatcmpl-extra-body",
                    "object": "chat.completion",
                    "created": 123,
                    "model": "gpt-4.1-mini",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "{\"answer\":\"ok\"}",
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
                    }
                }))
            }
        }

        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ValidateExtraBody)
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            ("think".to_string(), json!(false)),
            ("tensorzero::episode_id".to_string(), json!("episode-1")),
        ]);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .default_options(openai::Options::builder().extra_body(extra_body))
            .build()
            .unwrap();

        let result: SimpleOutput = openai.structured_prompt("Render".into()).await.unwrap();
        assert_eq!(result.answer, "ok");
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_via_responses_api_sends_extra_body() {
        struct ValidateExtraBody;

        impl Respond for ValidateExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["think"], false);
                assert_eq!(body["tensorzero::episode_id"], "episode-1");
                assert_eq!(body["model"], "gpt-4.1-mini");

                ResponseTemplate::new(200).set_body_json(json!({
                    "created_at": 0,
                    "id": "resp-extra-body",
                    "model": "gpt-4.1-mini",
                    "object": "response",
                    "status": "completed",
                    "output": [
                        {
                            "type": "message",
                            "id": "msg-1",
                            "role": "assistant",
                            "status": "completed",
                            "content": [
                                {"type": "output_text", "text": "{\"answer\":\"ok\"}", "annotations": []}
                            ]
                        }
                    ]
                }))
            }
        }

        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ValidateExtraBody)
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            ("think".to_string(), json!(false)),
            ("tensorzero::episode_id".to_string(), json!("episode-1")),
        ]);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .default_options(openai::Options::builder().extra_body(extra_body))
            .build()
            .unwrap();

        let result: SimpleOutput = openai.structured_prompt("Render".into()).await.unwrap();
        assert_eq!(result.answer, "ok");
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_surfaces_refusal_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-refusal",
                "object": "chat.completion",
                "created": 123,
                "model": "gpt-4.1-mini",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "refusal": "I cannot assist with that request.",
                        "annotations": []
                    },
                    "logprobs": null,
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 5,
                    "completion_tokens": 7,
                    "total_tokens": 12
                }
            })))
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = Client::with_config(config);

        let (usage_tx, mut usage_rx) = tokio::sync::mpsc::unbounded_channel();

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .on_usage(move |usage| {
                let _ = usage_tx.send(usage.total_tokens);
                Ok(())
            })
            .build()
            .unwrap();

        let err = openai
            .structured_prompt::<SimpleOutput>("Do something disallowed".into())
            .await
            .unwrap_err();

        assert!(
            matches!(err, LanguageModelError::PermanentError(_)),
            "expected PermanentError, got {err:?}"
        );
        assert!(
            err.to_string()
                .contains("I cannot assist with that request."),
            "expected refusal text in error, got: {err}"
        );
        let reported_total_tokens =
            tokio::time::timeout(std::time::Duration::from_secs(1), usage_rx.recv())
                .await
                .expect("timed out waiting for usage callback")
                .expect("usage channel closed without reporting usage");
        assert_eq!(reported_total_tokens, 12);
    }

    #[test_log::test(tokio::test)]
    async fn test_structured_prompt_via_responses_api_surfaces_refusal_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "created_at": 0,
                "id": "resp_refusal",
                "model": "gpt-4.1",
                "object": "response",
                "status": "completed",
                "output": [{
                    "id": "msg_refusal",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "refusal", "refusal": "I cannot assist with that."}]
                }]
            })))
            .mount(&mock_server)
            .await;

        let config = OpenAIConfig::new().with_api_base(mock_server.uri());
        let openai = OpenAI::builder()
            .client(Client::with_config(config))
            .default_prompt_model("gpt-4.1")
            .use_responses_api(true)
            .build()
            .unwrap();

        let err = openai
            .structured_prompt_dyn("test".into(), schema_for!(SimpleOutput))
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Model refused request: I cannot assist with that."),
            "expected refusal text in error, got: {err}"
        );
    }
}
