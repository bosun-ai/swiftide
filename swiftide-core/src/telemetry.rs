//! Shared `GenAI` tracing callsites. Export and subscriber configuration belong to applications.
use crate::chat_completion::{ChatCompletionStream, Usage, errors::LanguageModelError};
use std::time::Instant;
use tracing::{Instrument as _, Span, field::Empty};

/// Create one span at the provider boundary, before dispatching the request.
pub fn model_span(provider: &str, model: Option<&str>, batch: Option<usize>, stream: bool) -> Span {
    if let Some(size) = batch {
        return tracing::info_span!(target: "swiftide::gen_ai", "embeddings",
            otel.name = %format_args!("embeddings {}",model.unwrap_or_default()),
            otel.kind = if provider == "fastembed" { "internal" } else { "client" },
            gen_ai.operation.name = "embeddings",
            gen_ai.provider.name = provider,
            gen_ai.request.model = model,
            swiftide.batch.size = i64::try_from(size).ok(),
            gen_ai.response.model = Empty,
            gen_ai.usage.input_tokens = Empty,
            error.type = Empty,
            otel.status_code = Empty
        );
    }
    tracing::info_span!(target: "swiftide::gen_ai", "chat",
        otel.name = %format_args!("chat {}",model.unwrap_or_default()),
        otel.kind = "client",
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = provider,
        gen_ai.request.model = model,
        gen_ai.request.stream = stream,
        gen_ai.response.model = Empty,
        gen_ai.response.id = Empty,
        gen_ai.usage.reasoning.output_tokens = Empty,
        gen_ai.usage.input_tokens = Empty,
        gen_ai.usage.output_tokens = Empty,
        gen_ai.usage.cache_read.input_tokens = Empty,
        gen_ai.usage.cache_write.input_tokens = Empty,
        gen_ai.response.time_to_first_chunk = Empty,
        swiftide.cancelled = Empty,
        error.type = Empty,
        otel.status_code = Empty
    )
}

/// Record provider-reported usage without serializing the response.
pub fn usage(span: &Span, usage: &Usage) {
    if span.is_disabled() {
        return;
    }
    span.record("gen_ai.usage.input_tokens", i64::from(usage.prompt_tokens))
        .record(
            "gen_ai.usage.output_tokens",
            i64::from(usage.completion_tokens),
        )
        .record(
            "gen_ai.usage.cache_write.input_tokens",
            usage.cache_write_input_tokens().map(i64::from),
        );
    if let Some(details) = usage.normalized().details {
        span.record(
            "gen_ai.usage.reasoning.output_tokens",
            details.output.reasoning_tokens.map(i64::from),
        );
        span.record(
            "gen_ai.usage.cache_read.input_tokens",
            details.input.cached_tokens.map(i64::from),
        );
    }
}

fn failed(span: &Span, err: &LanguageModelError) {
    let kind = match err {
        LanguageModelError::TransientError(_) => "transient",
        LanguageModelError::PermanentError(_) => "permanent",
        LanguageModelError::ContextLengthExceeded(_) => "context_length_exceeded",
    };
    span.in_scope(|| {
        if span.metadata().is_some_and(|meta|meta.name()=="embeddings") {
            tracing::event!(name:"gen_ai.client.embeddings.exception", target:"swiftide::events", tracing::Level::WARN, exception.type=kind);
        } else {
            tracing::event!(name:"gen_ai.client.inference.exception", target:"swiftide::events", tracing::Level::WARN, exception.type=kind);
        }
    });
    span.record("error.type", kind)
        .record("otel.status_code", "ERROR");
}

/// Keep errors low cardinality and avoid exporting provider response bodies.
pub async fn request<T>(
    span: Span,
    future: impl Future<Output = Result<T, LanguageModelError>>,
) -> Result<T, LanguageModelError> {
    if span.is_disabled() {
        return future.await;
    }
    future
        .instrument(span.clone())
        .await
        .inspect_err(|err| failed(&span, err))
}

/// Keep the same request span through setup and polling, including early drop.
pub async fn stream(
    span: Span,
    future: impl Future<Output = ChatCompletionStream>,
) -> ChatCompletionStream {
    if span.is_disabled() {
        return future.await;
    }
    let started = Instant::now();
    let state = StreamState {
        span,
        finished: false,
    };
    let inner = future.instrument(state.span.clone()).await;
    let mut active = Some((inner, state));
    let mut first = true;
    Box::pin(futures_util::stream::poll_fn(move |cx| {
        let Some((inner, state)) = active.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        let entered = state.span.enter();
        let item = std::task::ready!(inner.as_mut().poll_next(cx));
        match &item {
            Some(Ok(chunk)) => {
                if first {
                    state.span.record(
                        "gen_ai.response.time_to_first_chunk",
                        started.elapsed().as_secs_f64(),
                    );
                    first = false;
                } else {
                    tracing::trace!(target: "swiftide::metrics::chunk", "output chunk");
                }
                if let Some(tokens) = &chunk.usage {
                    usage(&state.span, tokens);
                }
            }
            Some(Err(err)) => {
                failed(&state.span, err);
                state.finished = true;
            }
            None => state.finished = true,
        }
        drop(entered);
        if item.is_none() {
            active = None;
        }
        std::task::Poll::Ready(item)
    }))
}

struct StreamState {
    span: Span,
    finished: bool,
}
impl Drop for StreamState {
    fn drop(&mut self) {
        if !self.finished {
            self.span.record("swiftide.cancelled", true);
        }
    }
}
