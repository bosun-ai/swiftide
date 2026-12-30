//! Classify decoded output without serializing events or examining accumulated snapshots.
use async_openai::types::{
    chat::ChatCompletionMessageToolCallChunk,
    responses::{
        OutputContent, OutputItem, OutputMessageContent, ReasoningItemContent,
        ResponseStreamEvent as Event, SummaryPart,
    },
};

pub(crate) fn has_tool_delta(calls: &[ChatCompletionMessageToolCallChunk]) -> bool {
    calls
        .iter()
        .filter_map(|call| call.function.as_ref())
        .any(|function| {
            function.name.as_ref().is_some_and(|s| !s.is_empty())
                || function.arguments.as_ref().is_some_and(|s| !s.is_empty())
        })
}

pub(crate) fn has_output(event: &Event) -> bool {
    match event {
        Event::ResponseOutputTextDelta(e) => !e.delta.is_empty(),
        Event::ResponseRefusalDelta(e) => !e.delta.is_empty(),
        Event::ResponseReasoningTextDelta(e) => !e.delta.is_empty(),
        Event::ResponseReasoningSummaryTextDelta(e) => !e.delta.is_empty(),
        Event::ResponseAudioDelta(e) => !e.delta.is_empty(),
        Event::ResponseAudioTranscriptDelta(e) => !e.delta.is_empty(),
        Event::ResponseFunctionCallArgumentsDelta(e) => !e.delta.is_empty(),
        Event::ResponseMCPCallArgumentsDelta(e) => !e.delta.is_empty(),
        Event::ResponseImageGenerationCallPartialImage(e) => !e.partial_image_b64.is_empty(),
        Event::ResponseContentPartAdded(e) => match &e.part {
            OutputContent::OutputText(part) => !part.text.is_empty(),
            OutputContent::ReasoningText(part) => !part.text.is_empty(),
            OutputContent::Refusal(part) => !part.refusal.is_empty(),
        },
        Event::ResponseOutputItemAdded(e) => match &e.item {
            OutputItem::Message(message) => message.content.iter().any(|part| match part {
                OutputMessageContent::OutputText(part) => !part.text.is_empty(),
                OutputMessageContent::Refusal(part) => !part.refusal.is_empty(),
            }),
            OutputItem::FunctionCall(call) => !call.name.is_empty() || !call.arguments.is_empty(),
            OutputItem::Reasoning(item) => {
                item.encrypted_content
                    .as_ref()
                    .is_some_and(|s| !s.is_empty())
                    || item
                        .content
                        .iter()
                        .flatten()
                        .any(|ReasoningItemContent::ReasoningText(part)| !part.text.is_empty())
                    || item
                        .summary
                        .iter()
                        .any(|SummaryPart::SummaryText(part)| !part.text.is_empty())
            }
            _ => false,
        },
        _ => false,
    }
}
