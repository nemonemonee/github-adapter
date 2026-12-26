//! Opt-in, single-use encrypted-state recovery. Even hidden upstream output blocks replay.
use super::*;
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::policy::{Gate, ReplayPolicy};

const PRELUDE_BYTES: usize = 256 * 1024;
// One is still eligible at exactly the limit. Zero is permanently closed.
const OPEN: usize = PRELUDE_BYTES + 1;

pub(super) struct Trace {
    id: u64,
    credit: usize,
    request_id: Option<String>,
    retrying: Option<Arc<Recovery>>,
}

impl Trace {
    fn new(id: u64, candidate: bool) -> Self {
        Self {
            id,
            credit: if candidate { OPEN } else { 0 },
            request_id: None,
            retrying: None,
        }
    }

    pub(super) fn set_request_id(
        &mut self,
        headers: &reqwest::header::HeaderMap,
        redaction: &Redaction,
    ) {
        self.request_id = ["x-request-id", "x-github-request-id", "request-id"]
            .into_iter()
            .find_map(|key| {
                headers
                    .get(key)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| identifier(v, redaction))
            });
    }

    fn advance(&mut self, bytes: usize, output: bool) {
        self.credit = Gate::advance(self.credit, bytes, output);
    }

    pub(super) fn observe_json(&mut self, value: &Value) {
        if has_output(value) {
            self.advance(0, true);
        }
    }

    fn permits(&self, status: u16) -> bool {
        Gate::permits(self.credit, status)
    }

    pub(super) fn finish(&mut self, success: bool) {
        if let Some(recovery) = self.retrying.take() {
            recovery.outcome(self.id, if success { "succeeded" } else { "failed" });
        }
    }
}

// A stream may be dropped before its first poll or between any two frames.
// Only an actual retry holds a reference to the backend's diagnostic log.
impl Drop for Trace {
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[derive(Default)]
pub(super) struct Recovery {
    enabled: AtomicBool,
    sequence: AtomicU64,
    failures: StdMutex<VecDeque<(u64, Value)>>,
}

fn identifier(value: &str, redaction: &Redaction) -> Option<String> {
    (!value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:-".contains(&b))
        && redaction.text(value) == value)
        .then(|| value.to_owned())
}

fn encrypted_error(message: &str) -> bool {
    let s = message.to_ascii_lowercase();
    (s.contains("encrypted content")
        && s.contains("could not be verified")
        && (s.contains("could not be decrypted") || s.contains("could not be parsed")))
        || (s.contains("encrypted function output content")
            && s.contains("could not be decrypted or decoded"))
}

fn has_output(value: &Value) -> bool {
    let observed = |value: &Value| match value.get("output") {
        None | Some(Value::Null) => false,
        Some(Value::Array(output)) => !output.is_empty(),
        // Malformed output is not evidence that nothing was generated.
        Some(_) => true,
    };
    observed(value) || value.get("response").is_some_and(observed)
}

fn lifecycle(event: &SseEvent) -> bool {
    let output = event.data.as_ref().is_some_and(has_output);
    !output
        && (event.comment.is_some()
            || matches!(
                event.kind.as_str(),
                "response.created" | "response.in_progress"
            ))
}

impl Recovery {
    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(super) fn trace(&self, candidate: bool) -> Trace {
        Trace::new(self.sequence.fetch_add(1, Ordering::Relaxed), candidate)
    }

    pub(super) fn snapshot(&self) -> Value {
        self.failures
            .lock()
            .map(|entries| Value::Array(entries.iter().map(|(_, value)| value.clone()).collect()))
            .unwrap_or_else(|_| json!([]))
    }

    pub(super) fn observe_failure(
        &self,
        trace: &mut Trace,
        model: &str,
        event: &str,
        value: &Value,
        redaction: &Redaction,
    ) {
        // All failure transports must mark observed output before error conversion.
        trace.observe_json(value);
        let resource = value.get("response").unwrap_or(value);
        let error = resource.get("error").unwrap_or(resource);
        // Never retain upstream prose: it can contain prompts, credentials or ciphertext.
        let code = error["code"]
            .as_str()
            .or(error["type"].as_str())
            .filter(|code| {
                matches!(
                    *code,
                    "invalid_encrypted_content"
                        | "invalid_request_error"
                        | "server_error"
                        | "rate_limit_error"
                        | "context_length_exceeded"
                        | "model_max_prompt_tokens_exceeded"
                )
            })
            .unwrap_or("upstream_error");
        let value = json!({
            "event": event, "model": model, "error_code": code,
            "reason": if encrypted_error(error["message"].as_str().unwrap_or("")) { "encrypted_state_rejected" } else { "upstream_response_failed" },
            "response_id": resource["id"].as_str().and_then(|v| identifier(v, redaction)),
            "request_id": trace.request_id,
            "recovery": if self.enabled() { "not_attempted" } else { "disabled" },
        });
        if let Ok(mut entries) = self.failures.lock() {
            if let Some((_, previous)) = entries.iter_mut().find(|(id, _)| *id == trace.id) {
                let outcome = previous["recovery"].clone();
                *previous = value;
                previous["recovery"] = outcome;
            } else {
                if entries.len() == 10 {
                    entries.pop_front();
                }
                entries.push_back((trace.id, value));
            }
        }
    }

    pub(super) fn observe(&self, prepared: &mut Prepared, events: &[SseEvent], bytes: usize) {
        // Classify raw events, before the Freehand view can hide item snapshots.
        // Still record failure diagnostics when recovery is disabled or already closed.
        let watching = prepared.trace.credit != 0;
        let mut output = false;
        for event in events {
            if matches!(event.kind.as_str(), "response.failed" | "error") {
                if let Some(value) = &event.data {
                    self.observe_failure(
                        &mut prepared.trace,
                        &prepared.route.model,
                        &event.kind,
                        value,
                        &prepared.binding.redaction(),
                    );
                }
            } else if watching && !output && !event.done && !lifecycle(event) {
                output = true;
            }
        }
        if watching {
            prepared.trace.advance(bytes, output);
            prepared.release_stateless_input();
        }
    }

    fn outcome(&self, id: u64, outcome: &str) {
        if let Ok(mut entries) = self.failures.lock()
            && let Some((_, value)) = entries.iter_mut().find(|(key, _)| *key == id)
        {
            value["recovery"] = json!(outcome);
        }
    }

    /// Inspect without materializing an alternate transcript. Never discard the only
    /// context, a compaction, or an opaque item we do not understand.
    pub(super) fn candidate(&self, request: &Value, github_native: bool) -> bool {
        if !self.enabled() || !github_native {
            return false;
        }
        let Some(input) = request["input"].as_array() else {
            return false;
        };
        let mut changed = false;
        let mut retained = false;
        for item in input {
            if item["type"] == "compaction" {
                return false;
            }
            if item.get("encrypted_content").is_some() {
                changed = true;
                match item["type"].as_str() {
                    Some("reasoning") => continue,
                    Some("function_call_output")
                        if item["output"].is_string() || item["output"].is_array() => {}
                    _ => return false,
                }
            }
            retained = true;
        }
        changed && retained
    }
}

impl Prepared {
    fn release_stateless_input(&mut self) {
        if self.native && !self.reply.store && self.trace.credit == 0 {
            self.request = None;
        }
    }

    /// Every observed non-lifecycle frame closes the raw window first. Bound
    /// the re-encoded prelude independently: normalized events can be larger.
    pub(super) fn holding_prelude(&mut self, encoded: usize) -> bool {
        if self.trace.credit != 0 && encoded > PRELUDE_BYTES {
            self.trace.credit = 0;
            self.release_stateless_input();
        }
        self.trace.credit != 0
    }
}

impl Recovery {
    /// The request has one owner throughout. Rewrite it only after a recoverable
    /// failure and close the window before issuing another HTTP request.
    pub(super) fn retry(
        self: &Arc<Self>,
        prepared: &mut Prepared,
        error: &AdapterError,
    ) -> Result<bool> {
        if !prepared.trace.permits(error.status) || !encrypted_error(&error.message) {
            return Ok(false);
        }
        let input = prepared
            .request
            .as_mut()
            .and_then(|request| request["input"].as_array_mut())
            .ok_or_else(|| AdapterError::upstream("Missing replay input."))?;
        input.retain_mut(|item| {
            if item["type"] == "reasoning" && item.get("encrypted_content").is_some() {
                return false;
            }
            if item["type"] == "function_call_output"
                && let Some(fields) = item.as_object_mut()
            {
                fields.remove("encrypted_content");
            }
            true
        });
        prepared.outgoing = Outgoing::encode(prepared.request()?, true)?;
        prepared.trace.credit = 0;
        prepared.trace.request_id = None;
        prepared.trace.retrying = Some(self.clone());
        prepared.release_stateless_input();
        self.outcome(prepared.trace.id, "retrying");
        Ok(true)
    }
}

impl Backend {
    pub fn set_encrypted_state_recovery(&self, enabled: bool) {
        self.recovery.enabled.store(enabled, Ordering::Relaxed);
    }

    pub async fn complete_responses(&self, payload: Value, ctx: RequestContext) -> Result<Value> {
        let _guard = ctx.cancel_on_drop();
        let mut prepared = self
            .prepare(payload, RequestKind::Responses { stream: false }, &ctx)
            .await?;
        let mut result = self.complete_prepared(&mut prepared, &ctx).await;
        if let Err(error) = &result
            && self.recovery.retry(&mut prepared, error)?
        {
            result = self.complete_prepared(&mut prepared, &ctx).await;
            prepared.trace.finish(result.is_ok());
        }
        result
    }

    pub async fn stream_responses(
        self: Arc<Self>,
        payload: Value,
        ctx: RequestContext,
    ) -> Result<EventStream> {
        Ok(stream::events(self.response_frames(payload, ctx).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_four_recoverable_statuses_can_pass_an_open_window() {
        let open = Trace::new(1, true);
        let closed = Trace::new(2, false);
        for status in 0..=u16::MAX {
            assert_eq!(
                open.permits(status),
                matches!(status, 400 | 422 | 500 | 502)
            );
            assert!(!closed.permits(status));
        }
    }

    #[test]
    fn every_split_at_the_limit_preserves_one_credit_and_never_reopens() {
        for first in 0..=PRELUDE_BYTES {
            let remaining = Gate::advance(OPEN, first, false);
            let second = PRELUDE_BYTES - first;
            assert_eq!(Gate::advance(remaining, second, false), 1);
            assert_eq!(Gate::advance(remaining, second + 1, false), 0);
            let closed = Gate::advance(remaining, 0, true);
            assert_eq!(Gate::advance(closed, second, false), 0);
        }
        let mut trace = Trace::new(1, true);
        trace.advance(PRELUDE_BYTES, false);
        assert!(trace.permits(400));
        trace.advance(1, false);
        assert!(!trace.permits(400));
        trace.advance(usize::MAX, false);
        assert!(!trace.permits(400));
        assert_eq!(Gate::advance(OPEN, usize::MAX, false), 0);
    }

    #[test]
    fn only_empty_lifecycle_resources_can_be_held_as_recoverable_prelude() {
        for kind in ["response.created", "response.in_progress"] {
            assert!(lifecycle(&SseEvent::json(
                kind,
                json!({"type":kind,"response":{"output":[]}})
            )));
            for output in [
                json!([{"type":"message"}]),
                json!({"unexpected":"partial"}),
                json!("partial"),
            ] {
                let event = SseEvent::json(kind, json!({"type":kind,"response":{"output":output}}));
                assert!(!lifecycle(&event));
                let mut trace = Trace::new(1, true);
                trace.observe_json(&event.data.as_ref().unwrap()["response"]);
                assert!(!trace.permits(502));
            }
        }
    }
}
