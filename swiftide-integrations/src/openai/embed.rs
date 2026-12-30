use async_openai::types::embeddings::{CreateEmbeddingRequest, CreateEmbeddingResponse};
use async_trait::async_trait;

use swiftide_core::{
    EmbeddingModel, Embeddings,
    chat_completion::{Usage, errors::LanguageModelError},
};

use super::GenericOpenAI;
use crate::openai::openai_error_to_language_model_error;

#[async_trait]
impl<
    C: async_openai::config::Config
        + std::default::Default
        + Sync
        + Send
        + std::fmt::Debug
        + Clone
        + 'static,
> EmbeddingModel for GenericOpenAI<C>
{
    async fn embed(&self, input: Vec<String>) -> Result<Embeddings, LanguageModelError> {
        #[cfg(feature = "otel")]
        let span = swiftide_otel::telemetry::model_span(
            super::provider_name::<C>(),
            self.default_options.embed_model.as_deref(),
            Some(input.len()),
            false,
        );
        let call = async {
            let model = self
                .default_options
                .embed_model
                .as_ref()
                .ok_or(LanguageModelError::PermanentError("Model not set".into()))?;

            let request = self
                .embed_request_defaults()
                .model(model)
                .input(&input)
                .build()
                .map_err(LanguageModelError::permanent)?;

            tracing::debug!(
                num_chunks = input.len(),
                model = &model,
                "[Embed] Request to openai"
            );
            let response = self
                .client
                .embeddings()
                .create(request)
                .await
                .map_err(openai_error_to_language_model_error)?;

            let usage = Usage::from(&response.usage);

            // Only track usage for embedding calls, as requests and responses are extremely verbose
            self.track_completion(
                model,
                Some(&usage),
                None::<&CreateEmbeddingRequest>,
                None::<&CreateEmbeddingResponse>,
            );

            let num_embeddings = response.data.len();
            tracing::debug!(num_embeddings = num_embeddings, "[Embed] Response openai");

            // Each item carries the position of its input. OpenAI-compatible servers do not always
            // return the items in request order, and a misordered result would pair chunks with the
            // embeddings of other chunks. The sort is stable, so a server that reports the same
            // index for every item keeps its order.
            let mut data = response.data;
            data.sort_by_key(|d| d.index);

            Ok(data.into_iter().map(|d| d.embedding).collect())
        };
        #[cfg(feature = "otel")]
        let call = swiftide_otel::telemetry::request(span, call);
        call.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::OpenAI;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, Request, Respond, ResponseTemplate,
        matchers::{method, path},
    };

    #[test_log::test(tokio::test)]
    async fn test_embed_returns_error_when_model_missing() {
        let openai = OpenAI::builder().build().unwrap();
        let err = openai.embed(vec!["text".into()]).await.unwrap_err();
        assert!(matches!(err, LanguageModelError::PermanentError(_)));
    }

    #[allow(clippy::items_after_statements)]
    #[test_log::test(tokio::test)]
    async fn test_embed_success() {
        let mock_server = MockServer::start().await;

        let response_body = json!({
            "data": [{
                "embedding": [0.1, 0.2],
                "index": 0,
                "object": "embedding"
            }],
            "model": "text-embedding-3-small",
            "object": "list",
            "usage": {"prompt_tokens": 5, "total_tokens": 5}
        });

        struct ValidateEmbeddingRequest(serde_json::Value);

        impl Respond for ValidateEmbeddingRequest {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["model"], "text-embedding-3-small");
                assert!(body["input"].is_array());
                ResponseTemplate::new(200).set_body_json(self.0.clone())
            }
        }

        Mock::given(method("POST"))
            .and(path("/embeddings"))
            .respond_with(ValidateEmbeddingRequest(response_body))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_embed_model("text-embedding-3-small")
            .build()
            .unwrap();

        let embeddings = openai
            .embed(vec!["Hello".into(), "World".into()])
            .await
            .unwrap();

        assert_eq!(embeddings.len(), 1);
        assert_eq!(embeddings[0], vec![0.1, 0.2]);
    }

    // OpenAI-compatible servers may answer a batch out of request order; `index` is the input
    // position and must decide the order of the result.
    #[test_log::test(tokio::test)]
    async fn test_embed_orders_embeddings_by_index() {
        let mock_server = MockServer::start().await;

        let response_body = json!({
            "data": [
                {"embedding": [0.3, 0.3], "index": 2, "object": "embedding"},
                {"embedding": [0.1, 0.1], "index": 0, "object": "embedding"},
                {"embedding": [0.2, 0.2], "index": 1, "object": "embedding"}
            ],
            "model": "text-embedding-3-small",
            "object": "list",
            "usage": {"prompt_tokens": 6, "total_tokens": 6}
        });

        Mock::given(method("POST"))
            .and(path("/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
            .mount(&mock_server)
            .await;

        let config = async_openai::config::OpenAIConfig::new().with_api_base(mock_server.uri());
        let client = async_openai::Client::with_config(config);

        let openai = OpenAI::builder()
            .client(client)
            .default_embed_model("text-embedding-3-small")
            .build()
            .unwrap();

        let embeddings = openai
            .embed(vec!["a".into(), "b".into(), "c".into()])
            .await
            .unwrap();

        assert_eq!(
            embeddings,
            vec![vec![0.1, 0.1], vec![0.2, 0.2], vec![0.3, 0.3]]
        );
    }
}
