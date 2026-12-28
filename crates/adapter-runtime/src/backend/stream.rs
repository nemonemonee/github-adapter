//! Protocol-specific stream and resource validation, independent of backend state.

use crate::policy::{Delivery, Gate, ReplayPolicy};
use crate::transport::{self, Redaction};
use adapter_protocol::chat_stream::ChatResponseStream;
use adapter_protocol::identity::NativeStream;
use adapter_protocol::sse::SseEvent;
use adapter_protocol::{AdapterError, Result, Value};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;

pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent>> + Send + 'static>>;
pub(crate) type FrameStream =
    Pin<Box<dyn Stream<Item = std::result::Result<Frame, FrameError>> + Send + 'static>>;

#[derive(Debug)]
pub(crate) enum FrameError {
    /// Failed before an upstream response stream was accepted.
    PreAccept(AdapterError),
    /// Failed after an upstream response stream was accepted.
    Stream(AdapterError),
}

impl FrameError {
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::PreAccept(error) | Self::Stream(error) => error.status,
        }
    }

    pub(crate) fn is_pre_accept(&self) -> bool {
        matches!(self, Self::PreAccept(_))
    }

    pub(crate) fn into_error(self) -> AdapterError {
        match self {
            Self::PreAccept(error) | Self::Stream(error) => error,
        }
    }

    fn map(self, f: impl FnOnce(AdapterError) -> AdapterError) -> Self {
        match self {
            Self::PreAccept(error) => Self::PreAccept(f(error)),
            Self::Stream(error) => Self::Stream(f(error)),
        }
    }
}

impl From<AdapterError> for FrameError {
    fn from(error: AdapterError) -> Self {
        Self::Stream(error)
    }
}

#[derive(Debug)]
pub(crate) struct Frame {
    pub event: SseEvent,
    pub bytes: Bytes,
}

impl Frame {
    pub(crate) fn encode(event: SseEvent) -> Result<Self> {
        let bytes = event.to_bytes()?.into();
        Ok(Self { event, bytes })
    }
}

pub(super) fn events(stream: FrameStream) -> EventStream {
    Box::pin(stream.map(|item| match item {
        Ok(frame) => Ok(frame.event),
        Err(error) => Err(error.into_error()),
    }))
}

#[derive(Default)]
pub(super) struct OutputBudget {
    pub(super) bytes: usize,
}

impl OutputBudget {
    pub(super) fn event(&mut self, event: SseEvent) -> Result<Frame> {
        let frame = Frame::encode(event)?;
        self.bytes = self
            .bytes
            .checked_add(frame.bytes.len())
            .filter(|bytes| *bytes <= adapter_protocol::sse::MAX_SSE_STREAM_BYTES)
            .ok_or_else(|| {
                AdapterError::upstream("The outgoing SSE stream exceeds the byte limit.")
            })?;
        Ok(frame)
    }
}

pub(super) fn is_terminal(event: &SseEvent) -> bool {
    matches!(
        event.kind.as_str(),
        "response.completed" | "response.incomplete"
    )
}

pub(super) fn terminal_kind(response: &Value) -> Result<String> {
    match response.get("status").and_then(Value::as_str) {
        Some(status @ ("completed" | "incomplete")) => Ok(format!("response.{status}")),
        _ => Err(AdapterError::upstream(
            "The native response did not contain a terminal status.",
        )),
    }
}

pub(super) fn terminal_value(mut event: SseEvent) -> Result<Value> {
    event
        .data
        .as_mut()
        .and_then(|data| data.get_mut("response"))
        .filter(|value| value.is_object())
        .map(Value::take)
        .ok_or_else(|| AdapterError::upstream("The upstream omitted its Responses resource."))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ResourceUse {
    Inference,
    Background,
    Retrieval,
}

pub(super) fn resource_value(value: Value, usage: ResourceUse) -> Result<Value> {
    if !value
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
    {
        return Err(AdapterError::upstream(
            "A published response resource must contain an identifier.",
        ));
    }
    let terminal = matches!(value["status"].as_str(), Some("completed" | "incomplete"));
    let kind = if terminal {
        terminal_kind(&value)?
    } else {
        match value["status"].as_str() {
            Some("queued" | "in_progress") if usage != ResourceUse::Inference => {}
            Some("failed" | "cancelled") if usage == ResourceUse::Retrieval => {}
            _ => {
                return Err(AdapterError::upstream(
                    "The upstream returned an invalid response resource status.",
                ));
            }
        }
        // Retrieved failures are snapshots, not new failed inference events.
        "response.in_progress".to_owned()
    };
    let mut state = NativeStream::new();
    let event = state.push(SseEvent::json(
        &kind,
        serde_json::json!({"type":kind, "response":value}),
    ))?;
    if terminal {
        state.finish()?;
    }
    terminal_value(event)
}

pub(super) fn redacted_stream(stream: FrameStream, redaction: Redaction) -> FrameStream {
    Box::pin(stream.map(move |item| item.map_err(|e| e.map(|err| redaction.error(err)))))
}

fn is_rate_limit_exceeded(body: &Value) -> bool {
    let failure = body
        .get("response")
        .filter(|response| response.is_object())
        .unwrap_or(body);
    let nested = failure.get("error").filter(|error| error.is_object());
    nested
        .and_then(|error| error.get("code"))
        .or_else(|| failure.get("code"))
        .and_then(Value::as_str)
        == Some("rate_limit_exceeded")
}

pub(super) fn preserve_rate_limit(
    profile: super::Profile,
    body: &Value,
    mut error: AdapterError,
) -> AdapterError {
    if profile == super::Profile::Freehand
        && error.code == "rate_limited"
        && is_rate_limit_exceeded(body)
    {
        error.code = "rate_limit_exceeded".to_owned();
    }
    error
}

/// Freehand 0.1.6 substitutes any observed item.done snapshots for *all* of
/// response.output. Hide the upstream's, which can be partial or repeated, and
/// give it one validated list. Keep only opaque reasoning needed for the next turn.
pub(super) struct FreehandOutput {
    reasoning: BTreeMap<usize, Value>,
    emit_items: bool,
}

impl FreehandOutput {
    // Only called *after* NativeStream checked indexes, identity and coverage.
    fn publish(&mut self, event: &mut SseEvent) -> bool {
        if event.kind == "response.output_item.done" {
            if let Some(data) = &mut event.data
                && data["item"]["type"] == "reasoning"
                && data["item"]["encrypted_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                && let Some(index) = data["output_index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
            {
                self.reasoning
                    .insert(index, data["item"]["encrypted_content"].take());
            }
            return false;
        }
        if is_terminal(event)
            && let Some(data) = &mut event.data
        {
            for (index, content) in std::mem::take(&mut self.reasoning) {
                let item = &mut data["response"]["output"][index];
                if item["type"] == "reasoning"
                    && (item["encrypted_content"].is_null()
                        || item["encrypted_content"].as_str() == Some(""))
                {
                    item["encrypted_content"] = content;
                }
            }
        }
        true
    }

    /// The validated list as item events: `freehand check` fails without any.
    fn items(terminal: &SseEvent) -> Vec<SseEvent> {
        let data = terminal.data.as_ref();
        let output = data.and_then(|data| data["response"]["output"].as_array());
        let items = output.into_iter().flatten().enumerate();
        items
            .map(|(index, item)| {
                let kind = "response.output_item.done";
                let data = serde_json::json!({"type": kind, "output_index": index, "item": item});
                SseEvent::json(kind, data)
            })
            .collect()
    }
}

pub(super) enum Mode {
    Native {
        freehand: Option<FreehandOutput>,
        state: Box<NativeStream>,
    },
    Bridge(Box<ChatResponseStream>),
    Direct(DirectChat),
}

impl Mode {
    pub(super) fn native(profile: super::Profile, emit_items: bool) -> Self {
        Self::Native {
            freehand: (profile == super::Profile::Freehand).then(|| FreehandOutput {
                reasoning: BTreeMap::new(),
                emit_items,
            }),
            state: Box::default(),
        }
    }
    pub(super) fn bridge(request: &Value) -> Result<Self> {
        Ok(Self::Bridge(Box::new(ChatResponseStream::new(
            request, None,
        )?)))
    }

    pub(super) fn direct(&self) -> bool {
        matches!(self, Self::Direct(_))
    }

    pub(super) fn start(&mut self) -> Result<Vec<SseEvent>> {
        match self {
            Self::Bridge(state) => state.start(),
            _ => Ok(Vec::new()),
        }
    }

    /// Responses has a resource terminal and an optional [DONE] trailer.
    /// Chat uses [DONE] itself as the terminal. Comments never reopen either.
    pub(super) fn batch(
        &mut self,
        events: Vec<SseEvent>,
        pending: &mut Option<SseEvent>,
    ) -> Result<Vec<SseEvent>> {
        let mut ready = Vec::with_capacity(events.len());
        for mut event in events {
            let terminal = if let Self::Native { state, freehand } = self {
                let keep_rate_limit =
                    freehand.is_some() && event.data.as_ref().is_some_and(is_rate_limit_exceeded);
                event = state.push(event).map_err(|mut error| {
                    if keep_rate_limit && error.code == "rate_limited" {
                        error.code = "rate_limit_exceeded".to_owned();
                    }
                    error
                })?;
                if event.done
                    || freehand
                        .as_mut()
                        .is_some_and(|view| !view.publish(&mut event))
                {
                    continue;
                }
                is_terminal(&event)
            } else {
                event.done
            };
            if event.comment.is_some() {
                if pending.is_none() {
                    ready.push(event);
                }
                continue;
            }
            match Gate::delivery(pending.is_some(), terminal) {
                Delivery::Reject => {
                    return Err(AdapterError::upstream(
                        "The stream sent data after its terminal.",
                    ));
                }
                Delivery::Hold => *pending = Some(event),
                Delivery::Forward => match self {
                    Self::Native { .. } => ready.push(event),
                    Self::Bridge(state) => {
                        let data = event
                            .data
                            .ok_or_else(|| AdapterError::upstream("Missing Chat chunk."))?;
                        if event.kind == "error" {
                            let error = AdapterError::upstream("The Chat stream failed.");
                            return Err(error.described_by(&data));
                        }
                        ready.extend(state.feed(&data)?);
                    }
                    Self::Direct(state) => {
                        state.accept(&event)?;
                        ready.push(event);
                    }
                },
            }
        }
        Ok(ready)
    }

    /// Called only after the last body byte, decompression trailer and SSE line.
    pub(super) fn finish(&mut self, pending: Option<SseEvent>) -> Result<Vec<SseEvent>> {
        let terminal = pending.ok_or_else(|| {
            AdapterError::upstream("The upstream closed the stream before its terminal event.")
        })?;
        let mut ready = Vec::new();
        match self {
            Self::Native { state, freehand } => {
                state.finish()?;
                if freehand.as_ref().is_some_and(|view| view.emit_items) {
                    ready = FreehandOutput::items(&terminal);
                }
            }
            Self::Bridge(state) => return state.finish(),
            Self::Direct(state) if state.seen.is_empty() || state.seen != state.finished => {
                return Err(AdapterError::upstream(
                    "The Chat stream ended before its finish reasons.",
                ));
            }
            Self::Direct(_) => {}
        }
        ready.push(terminal);
        Ok(ready)
    }
}

#[derive(Default)]
pub(super) struct DirectChat {
    id: Option<String>,
    seen: BTreeSet<u64>,
    finished: BTreeSet<u64>,
}

impl DirectChat {
    fn accept(&mut self, event: &SseEvent) -> Result<()> {
        let data = event
            .data
            .as_ref()
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                AdapterError::upstream("The upstream returned an invalid Chat chunk.")
            })?;
        if event.kind == "error" || data.get("error").is_some_and(|error| !error.is_null()) {
            return Err(AdapterError::upstream("The Chat stream failed.").described_by(data));
        }
        if data
            .get("object")
            .is_some_and(|value| value != "chat.completion.chunk")
        {
            return Err(AdapterError::upstream(
                "The upstream returned an invalid Chat chunk object.",
            ));
        }
        if let Some(id) = data.get("id").filter(|value| !value.is_null()) {
            let id = id
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| AdapterError::upstream("The Chat chunk ID is invalid."))?;
            if self.id.as_deref().is_some_and(|previous| previous != id) {
                return Err(AdapterError::upstream(
                    "The Chat stream changed its completion ID.",
                ));
            }
            self.id = Some(id.to_owned());
        }
        validate_direct_usage(data.get("usage"))?;
        let choices = data
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| AdapterError::upstream("The Chat chunk has invalid choices."))?;
        let mut present = BTreeSet::new();
        for choice in choices {
            let index = choice
                .get("index")
                .and_then(transport::unsigned)
                .ok_or_else(|| {
                    AdapterError::upstream("The Chat chunk has an invalid choice index.")
                })?;
            if !present.insert(index)
                || self.finished.contains(&index)
                || !choice.get("delta").is_some_and(Value::is_object)
            {
                return Err(AdapterError::upstream(
                    "The Chat chunk has an invalid or already finished choice.",
                ));
            }
            self.seen.insert(index);
            if let Some(reason) = choice.get("finish_reason").filter(|value| !value.is_null()) {
                if !reason.as_str().is_some_and(|reason| !reason.is_empty()) {
                    return Err(AdapterError::upstream("The Chat finish reason is invalid."));
                }
                self.finished.insert(index);
            }
        }
        Ok(())
    }
}

fn validate_direct_usage(usage: Option<&Value>) -> Result<()> {
    let Some(usage) = usage.filter(|usage| !usage.is_null()) else {
        return Ok(());
    };
    let object = usage
        .as_object()
        .ok_or_else(|| AdapterError::upstream("The Chat usage must be an object."))?;
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "reasoning_tokens",
    ] {
        if object
            .get(key)
            .is_some_and(|value| !value.is_null() && transport::unsigned(value).is_none())
        {
            return Err(AdapterError::upstream(
                "The Chat usage contains invalid token counts.",
            ));
        }
    }
    if object
        .get("prompt_tokens")
        .is_some_and(|value| !value.is_null())
        && object
            .get("completion_tokens")
            .is_some_and(|value| !value.is_null())
    {
        adapter_protocol::usage::convert_usage(usage)
            .map_err(|error| AdapterError::upstream(error.message))?;
    }
    Ok(())
}

pub(super) fn validate_chat_completion(value: &Value) -> Result<()> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(AdapterError::upstream("The Chat completion failed.").described_by(value));
    }
    if value
        .get("object")
        .is_some_and(|object| object != "chat.completion")
    {
        return Err(AdapterError::upstream(
            "The upstream returned an invalid Chat completion object.",
        ));
    }
    let choices = value
        .get("choices")
        .and_then(Value::as_array)
        .filter(|choices| !choices.is_empty())
        .ok_or_else(|| {
            AdapterError::upstream("The upstream returned invalid Chat completion choices.")
        })?;
    let mut seen = BTreeSet::new();
    for (default, choice) in choices.iter().enumerate() {
        let index = match choice.get("index") {
            Some(index) => transport::unsigned(index).ok_or_else(|| {
                AdapterError::upstream("The Chat completion choice index is invalid.")
            })?,
            None => default as u64,
        };
        if !seen.insert(index)
            || !choice.get("message").is_some_and(Value::is_object)
            || !choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| !reason.is_empty())
        {
            return Err(AdapterError::upstream(
                "The upstream returned an invalid Chat completion choice.",
            ));
        }
    }
    validate_direct_usage(value.get("usage"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Profile;
    use serde_json::json;

    #[test]
    fn freehand_mode_skips_item_events_when_buffered_and_ignores_empty_ciphertext() {
        for emit_items in [false, true] {
            let mut mode = Mode::native(Profile::Freehand, emit_items);
            let mut pending = None;
            let events = vec![
                SseEvent::json(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {
                            "id": "rs_0",
                            "type": "reasoning",
                            "summary": [],
                            "encrypted_content": "opaque-keep",
                        },
                    }),
                ),
                SseEvent::json(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {
                            "id": "rs_0",
                            "type": "reasoning",
                            "summary": [],
                            "encrypted_content": "",
                        },
                    }),
                ),
                SseEvent::json(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 1,
                        "item": {
                            "id": "rs_1",
                            "type": "reasoning",
                            "summary": [],
                            "encrypted_content": "",
                        },
                    }),
                ),
                SseEvent::json(
                    "response.completed",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp",
                            "status": "completed",
                            "output": [
                                {"id": "rs_0", "type": "reasoning", "summary": []},
                                {"id": "rs_1", "type": "reasoning", "summary": []},
                            ],
                        },
                    }),
                ),
            ];
            assert!(mode.batch(events, &mut pending).unwrap().is_empty());
            let finished = mode.finish(pending).unwrap();
            assert_eq!(finished.len(), if emit_items { 3 } else { 1 });
            let terminal = terminal_value(finished.into_iter().next_back().unwrap()).unwrap();
            assert_eq!(terminal["output"][0]["encrypted_content"], "opaque-keep");
            assert!(terminal["output"][1].get("encrypted_content").is_none());
        }
    }

    #[test]
    fn freehand_native_mode_preserves_in_stream_rate_limit_exceeded() {
        for (profile, expected) in [
            (Profile::Freehand, "rate_limit_exceeded"),
            (Profile::Standard, "rate_limited"),
        ] {
            let mut mode = Mode::native(profile, true);
            let mut pending = None;
            let failure = SseEvent::json(
                "response.failed",
                json!({
                    "type": "response.failed",
                    "response": {
                        "error": {
                            "code": "rate_limit_exceeded",
                            "message": "Rate limit reached. Try again in 1800 seconds.",
                        },
                    },
                }),
            );
            let error = mode.batch(vec![failure], &mut pending).unwrap_err();
            assert_eq!(error.status, 502);
            assert_eq!(error.code, expected);
        }
    }
}
