use swiftide_core::chat_completion::Usage;

/// Count each completed response once, including the final response of a streamed step.
#[derive(Debug, Default)]
pub(super) struct InvocationUsage {
    totals: Option<(i64, i64)>,
}

impl InvocationUsage {
    pub(super) fn include(&mut self, usage: &Usage) {
        let (input, output) = self.totals.get_or_insert((0, 0));
        *input += i64::from(usage.prompt_tokens);
        *output += i64::from(usage.completion_tokens);
    }
    pub(super) fn record(&self, span: &tracing::Span) {
        if let Some((input, output)) = self.totals {
            span.record("gen_ai.usage.input_tokens", input)
                .record("gen_ai.usage.output_tokens", output);
        }
    }
}
