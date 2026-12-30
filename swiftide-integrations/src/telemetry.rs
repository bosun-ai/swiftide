use swiftide_core::chat_completion::{
    ChatCompletionRequest, ChatCompletionResponse, errors::LanguageModelError,
};

pub(crate) async fn chat(
    provider: &str,
    model: Option<&str>,
    request: &ChatCompletionRequest<'_>,
    call: impl Future<Output = Result<ChatCompletionResponse, LanguageModelError>>,
) -> Result<ChatCompletionResponse, LanguageModelError> {
    #[cfg(not(feature = "otel"))]
    let _ = request;
    let span = swiftide_core::telemetry::model_span(provider, model, None, false);
    swiftide_core::telemetry::request(span, async {
        let response = call.await?;
        #[cfg(feature = "otel")]
        swiftide_otel::details(
            || {
                request
                    .messages()
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        swiftide_core::chat_completion::ChatMessage::User(text) => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
            },
            response.message(),
            provider,
            model,
        );
        Ok(response)
    })
    .await
}
