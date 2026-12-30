//! Shared GenAI tracing callsites. Export and subscriber configuration belong to applications.
use crate::chat_completion::{ChatCompletionStream, Usage, errors::LanguageModelError};
use std::time::Instant;
use tracing::{Instrument as _, Span, field::Empty};

/// Create one span at the provider boundary, before dispatching the request.
pub fn model_span(provider: &str, model: Option<&str>, batch: Option<usize>, stream: bool) -> Span {
    let operation = if batch.is_some() { "embeddings" } else { "chat" };
    tracing::info_span!(target: "swiftide::gen_ai", "model",
        otel.name = %format_args!("{operation} {}",model.unwrap_or_default()),
        otel.kind = if provider == "fastembed" { "internal" } else { "client" },
        gen_ai.operation.name = operation, gen_ai.provider.name = provider,
        gen_ai.request.model = model, gen_ai.request.stream = batch.is_none().then_some(stream),
        swiftide.batch.size = batch.and_then(|n|i64::try_from(n).ok()), gen_ai.response.model = Empty, gen_ai.response.id = Empty,
        gen_ai.usage.input_tokens = Empty, gen_ai.usage.output_tokens = Empty,
        gen_ai.usage.cache_read.input_tokens = Empty, gen_ai.usage.cache_write.input_tokens = Empty,
        gen_ai.response.time_to_first_chunk = Empty, swiftide.cancelled = Empty,
        error.type = Empty, otel.status_code = Empty)
}

/// Record provider-reported usage without serializing the response.
pub fn usage(span: &Span, usage: &Usage) {
    span.record("gen_ai.usage.input_tokens", i64::from(usage.prompt_tokens))
        .record("gen_ai.usage.output_tokens", i64::from(usage.completion_tokens))
        .record("gen_ai.usage.cache_write.input_tokens", usage.cache_write_input_tokens().map(i64::from));
    if let Some(details) = usage.normalized().details {
        span.record("gen_ai.usage.cache_read.input_tokens", details.input.cached_tokens.map(i64::from));
    }
}

fn failed(span: &Span,err:&LanguageModelError) {
    let kind=match err {
        LanguageModelError::TransientError(_)=>"transient",
        LanguageModelError::PermanentError(_)=>"permanent",
        LanguageModelError::ContextLengthExceeded(_)=>"context_length_exceeded",
    };
    span.record("error.type",kind).record("otel.status_code","ERROR");
}

/// Keep errors low cardinality and avoid exporting provider response bodies.
pub async fn request<T>(span: Span, future: impl Future<Output=Result<T, LanguageModelError>>) -> Result<T, LanguageModelError> {
    if span.is_disabled() { return future.await; }
    future.instrument(span.clone()).await.inspect_err(|err| failed(&span,err))
}

/// Keep the same request span through setup and polling, including early drop.
pub async fn stream(span: Span, future: impl Future<Output=ChatCompletionStream>) -> ChatCompletionStream {
    if span.is_disabled() { return future.await; }
    let started = Instant::now();
    let mut inner = future.instrument(span.clone()).await;
    let mut state = StreamState { span, finished: false };
    let mut first = true;
    Box::pin(futures_util::stream::poll_fn(move |cx| {
        let _entered = state.span.enter();
        let item = std::task::ready!(inner.as_mut().poll_next(cx));
        match &item {
            Some(Ok(chunk)) => {
                if first {
                    state.span.record("gen_ai.response.time_to_first_chunk",started.elapsed().as_secs_f64());
                    first = false;
                }
                if let Some(tokens) = &chunk.usage { usage(&state.span,tokens); }
            }
            Some(Err(err)) => { failed(&state.span,err); state.finished=true; }
            None => state.finished=true,
        }
        std::task::Poll::Ready(item)
    }))
}

struct StreamState { span: Span, finished: bool }
impl Drop for StreamState {
    fn drop(&mut self) {
        if !self.finished { self.span.record("swiftide.cancelled",true); }
    }
}
