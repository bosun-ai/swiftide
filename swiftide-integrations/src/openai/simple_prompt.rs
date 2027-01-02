//! This module provides an implementation of the `SimplePrompt` trait for the `OpenAI` struct.
//! It defines an asynchronous function to interact with the `OpenAI` API, allowing prompt
//! processing and generating responses as part of the Swiftide system.

use async_openai::types::chat::{
    ChatCompletionRequestUserMessageArgs, CreateChatCompletionResponse,
};
use async_trait::async_trait;
use swiftide_core::{
    SimplePrompt,
    chat_completion::{Usage, errors::LanguageModelError},
    prompt::Prompt,
};

use super::responses_api::{build_responses_request_from_prompt, response_to_chat_completion};
use super::{GenericOpenAI, openai_error_to_language_model_error, request_body_with_extra_body};
use anyhow::Result;

/// The `SimplePrompt` trait defines a method for sending a prompt to an AI model and receiving a
/// response.
#[async_trait]
impl<
    C: async_openai::config::Config
        + std::default::Default
        + Sync
        + Send
        + std::fmt::Debug
        + Clone
        + 'static,
> SimplePrompt for GenericOpenAI<C>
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
    async fn prompt(&self, prompt: Prompt) -> Result<String, LanguageModelError> {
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
                return self.prompt_via_responses_api(prompt).await;
            }

            // Retrieve the model from the default options, returning an error if not set.
            let model = self
                .default_options
                .prompt_model
                .as_ref()
                .ok_or_else(|| LanguageModelError::PermanentError("Model not set".into()))?;

            // Build the request to be sent to the OpenAI API.
            let request = self
                .chat_completion_request_defaults()
                .model(model)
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

            let message = response
                .choices
                .first()
                .and_then(|choice| {
                    choice
                        .message
                        .content
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| choice.message.refusal.as_deref().filter(|s| !s.is_empty()))
                        .or(choice.message.content.as_deref())
                        .map(ToOwned::to_owned)
                })
                .ok_or_else(|| {
                    LanguageModelError::PermanentError("Expected content in response".into())
                })?;

            let usage = response.usage.as_ref().map(Usage::from);

            self.track_completion(model, usage.as_ref(), Some(&request), Some(&response));

            Ok(message)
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
    async fn prompt_via_responses_api(&self, prompt: Prompt) -> Result<String, LanguageModelError> {
        let prompt_text = prompt.render().map_err(LanguageModelError::permanent)?;
        let model = self
            .default_options
            .prompt_model
            .as_ref()
            .ok_or_else(|| LanguageModelError::PermanentError("Model not set".into()))?;

        let create_request = build_responses_request_from_prompt(self, prompt_text)?;

        let body = request_body_with_extra_body(&create_request, &self.default_options.extra_body)?;
        let response = self
            .client
            .responses()
            .create_byot(body)
            .await
            .map_err(openai_error_to_language_model_error)?;

        let mut completion = response_to_chat_completion(response)?;

        self.track_completion(
            model,
            completion.usage.as_ref(),
            Some(&create_request),
            Some(&completion),
        );

        completion.message.take().ok_or_else(|| {
            LanguageModelError::PermanentError("Expected content in response".into())
        })
    }
}

#[allow(clippy::items_after_statements)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::OpenAI;
    use serde_json::Value;
    use wiremock::{
        Mock, MockServer, Request, Respond, ResponseTemplate,
        matchers::{method, path},
    };

    #[test_log::test(tokio::test)]
    async fn test_prompt_errors_when_model_missing() {
        let openai = OpenAI::builder().build().unwrap();
        let result = openai.prompt("hello".into()).await;
        assert!(matches!(result, Err(LanguageModelError::PermanentError(_))));
    }

    #[test_log::test(tokio::test)]
    async fn test_prompt_via_responses_api_returns_message() {
        let mock_server = MockServer::start().await;

        let response_body = serde_json::json!({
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
                        {"type": "output_text", "text": "Hello world", "annotations": []}
                    ]
                }
            ],
            "usage": {
                "input_tokens": 4,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 2,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 6
            }
        });

        struct ValidatePromptRequest {
            response: Value,
        }

        impl Respond for ValidatePromptRequest {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let payload: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(payload["model"], self.response["model"]);
                let items = payload["input"].as_array().expect("array input");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["type"], "message");
                ResponseTemplate::new(200).set_body_json(self.response.clone())
            }
        }

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ValidatePromptRequest {
                response: response_body,
            })
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .build()
            .unwrap();

        let result = openai.prompt("Say hi".into()).await.unwrap();
        assert_eq!(result, "Hello world");
    }

    #[test_log::test(tokio::test)]
    async fn test_prompt_via_responses_api_missing_output_errors() {
        let mock_server = MockServer::start().await;
        let empty_response = serde_json::json!({
            "created_at": 0,
            "id": "resp",
            "model": "gpt-4.1-mini",
            "object": "response",
            "output": [],
            "status": "completed"
        });

        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(empty_response))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .build()
            .unwrap();

        let err = openai.prompt("test".into()).await.unwrap_err();
        assert!(matches!(err, LanguageModelError::PermanentError(_)));
    }

    #[test_log::test(tokio::test)]
    async fn test_prompt_sends_extra_body() {
        struct ValidateExtraBody;

        impl Respond for ValidateExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["think"], false);
                assert_eq!(body["tensorzero::episode_id"], "episode-1");
                assert_eq!(body["model"], "gpt-4.1-mini");

                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chatcmpl-extra-body",
                    "object": "chat.completion",
                    "created": 123,
                    "model": "gpt-4.1-mini",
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

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            ("think".to_string(), serde_json::json!(false)),
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("episode-1"),
            ),
        ]);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .default_options(crate::openai::Options::builder().extra_body(extra_body))
            .build()
            .unwrap();

        let result = openai.prompt("Say hi".into()).await.unwrap();
        assert_eq!(result, "extra body validated");
    }

    #[test_log::test(tokio::test)]
    async fn test_prompt_via_responses_api_sends_extra_body() {
        struct ValidateExtraBody;

        impl Respond for ValidateExtraBody {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: Value = serde_json::from_slice(&request.body).unwrap();

                assert_eq!(body["think"], false);
                assert_eq!(body["tensorzero::episode_id"], "episode-1");
                assert_eq!(body["model"], "gpt-4.1-mini");

                ResponseTemplate::new(200).set_body_json(serde_json::json!({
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
                                {"type": "output_text", "text": "responses extra body validated", "annotations": []}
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

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let extra_body = serde_json::Map::from_iter([
            ("think".to_string(), serde_json::json!(false)),
            (
                "tensorzero::episode_id".to_string(),
                serde_json::json!("episode-1"),
            ),
        ]);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .use_responses_api(true)
            .default_options(crate::openai::Options::builder().extra_body(extra_body))
            .build()
            .unwrap();

        let result = openai.prompt("Say hi".into()).await.unwrap();
        assert_eq!(result, "responses extra body validated");
    }

    #[test_log::test(tokio::test)]
    async fn test_prompt_surfaces_refusal_when_content_is_null() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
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

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_prompt_model("gpt-4.1-mini")
            .build()
            .unwrap();

        let result = openai
            .prompt("Do something disallowed".into())
            .await
            .unwrap();
        assert_eq!(result, "I cannot assist with that request.");
    }
}
