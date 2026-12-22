use crate::policy::{Gate, ReplayPolicy};
use crate::selection::AccountScope;
use adapter_protocol::{AdapterError, Result, Value};
use serde::Serialize;
use serde_json::json;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct HistoryLimits {
    pub ttl: Duration,
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(1800),
            max_entries: 128,
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(PartialEq)]
pub struct StoredResponse {
    pub scope: AccountScope,
    pub route: String,
    pub request: Value,
    pub response: Value,
}

impl fmt::Debug for StoredResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredResponse")
            .field("scope", &self.scope)
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct HistoryEnvelope<'a> {
    request: &'a Value,
    response: &'a Value,
    route: &'a str,
}

struct Entry {
    id: String,
    value: Arc<StoredResponse>,
    expires_at: Instant,
    serialized_bytes: usize,
}

// Expiry already visits the whole bounded cache (128 entries by default).
// One queue owns both the value and its recency: no parallel key index to repair.
#[derive(Default)]
struct Entries {
    oldest_first: VecDeque<Entry>,
    bytes: usize,
}

impl Entries {
    fn position(&self, id: &str) -> Option<usize> {
        self.oldest_first.iter().position(|item| item.id == id)
    }

    fn remove(&mut self, index: usize) -> Option<Entry> {
        let entry = self.oldest_first.remove(index)?;
        self.bytes -= entry.serialized_bytes;
        Some(entry)
    }

    fn expire(&mut self, now: Instant) {
        self.oldest_first.retain(|entry| {
            if entry.expires_at > now {
                return true;
            }
            self.bytes -= entry.serialized_bytes;
            false
        });
    }

    fn promote(&mut self, index: usize) {
        if let Some(entry) = self.oldest_first.remove(index) {
            self.oldest_first.push_back(entry);
        }
    }

    fn insert(&mut self, entry: Entry, limits: HistoryLimits) -> Result<()> {
        // The new entry was measured against max_bytes before reaching here;
        // an empty queue always fits it. Every eviction strictly reduces count.
        while self.oldest_first.len() >= limits.max_entries
            || !Gate::fits(self.bytes, entry.serialized_bytes, limits.max_bytes)
        {
            self.remove(0).ok_or_else(|| {
                AdapterError::new(
                    500,
                    "history_invariant",
                    "History eviction state is inconsistent.",
                )
            })?;
        }
        self.bytes += entry.serialized_bytes;
        self.oldest_first.push_back(entry);
        Ok(())
    }
}

pub struct ResponseHistory {
    scope: AccountScope,
    limits: HistoryLimits,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    entries: Mutex<Entries>,
}

impl ResponseHistory {
    pub fn new(scope: AccountScope, limits: HistoryLimits) -> Result<Self> {
        Self::with_clock(scope, limits, Arc::new(Instant::now))
    }

    pub fn with_clock(
        scope: AccountScope,
        limits: HistoryLimits,
        clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Result<Self> {
        if limits.ttl.is_zero() || limits.max_entries == 0 || limits.max_bytes == 0 {
            return Err(AdapterError::invalid("History limits must be positive."));
        }
        Ok(Self {
            scope,
            limits,
            clock,
            entries: Mutex::new(Entries::default()),
        })
    }

    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Entries>> {
        self.entries.lock().map_err(|_| {
            AdapterError::new(
                500,
                "history_unavailable",
                "Response history is unavailable after an internal failure.",
            )
        })
    }

    pub fn remember(&self, request: Value, response: Value, route: &str) -> Result<bool> {
        let id = terminal_id(&response)?;
        if route.is_empty() || !request.is_object() {
            return Err(AdapterError::upstream(
                "Cannot retain an invalid request or route.",
            ));
        }
        let envelope = HistoryEnvelope {
            request: &request,
            response: &response,
            route,
        };
        let size = adapter_protocol::json::encoded_len(&envelope, self.limits.max_bytes)
            .map_err(|_| AdapterError::upstream("Cannot serialize response history."))?;
        let mut entries = self.locked()?;
        let now = (self.clock)();
        entries.expire(now);
        if let Some(index) = entries.position(id) {
            let previous = &entries.oldest_first[index].value;
            if previous.route != route
                || previous.request != request
                || previous.response != response
            {
                return Err(AdapterError::upstream(
                    "Upstream reused a response identifier for a different request.",
                ));
            }
            entries.promote(index);
            return Ok(true);
        }
        // Never downgrade a collision to store:false, or evict existing data
        // for an entry too large to fit even in an empty history.
        let Some(serialized_bytes) = size else {
            return Ok(false);
        };
        let expires_at = now.checked_add(self.limits.ttl).ok_or_else(|| {
            AdapterError::invalid("History TTL exceeds the monotonic clock range.")
        })?;
        entries.insert(
            Entry {
                id: id.into(),
                value: Arc::new(StoredResponse {
                    scope: self.scope.clone(),
                    route: route.into(),
                    request,
                    response,
                }),
                expires_at,
                serialized_bytes,
            },
            self.limits,
        )?;
        Ok(true)
    }

    pub fn read(&self, id: &str) -> Result<Arc<StoredResponse>> {
        self.lookup(id, None)
    }

    fn lookup(&self, id: &str, continuation: Option<(&str, &str)>) -> Result<Arc<StoredResponse>> {
        if id.is_empty() {
            return Err(AdapterError::invalid(
                "previous_response_id must be a nonempty string.",
            ));
        }
        let mut entries = self.locked()?;
        entries.expire((self.clock)());
        let index = entries.position(id)
            .ok_or_else(|| AdapterError::new(
                404, "history_unavailable",
                "Response history is unknown, expired, or evicted in this provider/account. Resend full input.",
            ))?;
        let value = &entries.oldest_first[index].value;
        // Check ownership under the same lock as promotion. A rejected
        // continuation must not keep another route's entry hot.
        if let Some((route, model)) = continuation
            && (value.scope != self.scope
                || value.route != route
                || value.request["model"] != model)
        {
            return Err(AdapterError::invalid(
                "Response history belongs to a different model or protocol route. Start a new conversation.",
            ));
        }
        let value = Arc::clone(value);
        entries.promote(index);
        Ok(value)
    }

    pub fn expand(&self, request: &Value, route: &str, model: &str) -> Result<Value> {
        let mut expanded = request.clone();
        self.expand_in_place(&mut expanded, route, model)?;
        Ok(expanded)
    }

    /// Only the saved prefix is shared. An owned incoming transcript stays in place.
    pub(crate) fn expand_in_place(
        &self,
        request: &mut Value,
        route: &str,
        model: &str,
    ) -> Result<()> {
        let expanded = request
            .as_object_mut()
            .ok_or_else(|| AdapterError::invalid("Responses request must be an object."))?;
        let previous = expanded.remove("previous_response_id");
        let Some(previous) = previous.filter(|value| !value.is_null()) else {
            return Ok(());
        };
        let previous = previous
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AdapterError::invalid("previous_response_id must be a nonempty string.")
            })?;
        if let Some(input) = expanded.get("input") {
            validate_input(input)?;
        }
        let record = self.lookup(previous, Some((route, model)))?;
        let mut input = input_items(record.request.get("input"))?;
        input.extend(
            record.response["output"]
                .as_array()
                .ok_or_else(|| AdapterError::upstream("Retained response has invalid output."))?
                .iter()
                .cloned(),
        );
        if let Some(value) = expanded.get_mut("input") {
            match value.take() {
                Value::Array(items) => input.extend(items),
                text => input.push(json!({"role":"user", "content":text})),
            }
        }
        expanded.insert("input".into(), Value::Array(input));
        Ok(())
    }

    pub fn discard(&self, id: &str) -> Result<bool> {
        let mut entries = self.locked()?;
        entries.expire((self.clock)());
        Ok(entries
            .position(id)
            .and_then(|index| entries.remove(index))
            .is_some())
    }

    pub fn statistics(&self) -> Result<Value> {
        let mut entries = self.locked()?;
        entries.expire((self.clock)());
        Ok(json!({
            "entries": entries.oldest_first.len(), "serialized_bytes": entries.bytes,
            "max_entries": self.limits.max_entries, "max_bytes": self.limits.max_bytes,
            "ttl_seconds": self.limits.ttl.as_secs_f64(),
        }))
    }
}

/// A declared `incomplete` resource is a valid terminal. A broken transport
/// never reaches this boundary, and a resource carrying an error is not a success.
pub(crate) fn terminal_id(response: &Value) -> Result<&str> {
    match (response["id"].as_str(), response["status"].as_str()) {
        (Some(id), Some("completed" | "incomplete"))
            if !id.is_empty() && response["output"].is_array() && response["error"].is_null() =>
        {
            Ok(id)
        }
        _ => Err(AdapterError::upstream(
            "The upstream returned an invalid terminal response.",
        )),
    }
}

pub(crate) fn validate_input(input: &Value) -> Result<()> {
    if input.is_string()
        || input
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_object))
    {
        return Ok(());
    }
    Err(AdapterError::invalid(
        "input must be a string or an array of objects.",
    ))
}

pub fn input_items(value: Option<&Value>) -> Result<Vec<Value>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    validate_input(value)?;
    Ok(match value {
        Value::Array(items) => items.clone(),
        text => vec![json!({"role":"user", "content":text})],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::Provider;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn record(id: &str) -> Value {
        json!({"id": id, "status": "completed", "output": [
            {"id": "item", "type": "reasoning", "encrypted_content": "synthetic-state"}
        ]})
    }

    fn store(limits: HistoryLimits) -> ResponseHistory {
        ResponseHistory::new(
            AccountScope::new(Provider::Github, "fixture").unwrap(),
            limits,
        )
        .unwrap()
    }

    #[test]
    fn continuation_retains_output_but_does_not_inherit_instructions() {
        let history = store(HistoryLimits::default());
        history
            .remember(
                json!({"model": "fixture", "input": "first", "instructions": "old"}),
                record("one"),
                "/responses",
            )
            .unwrap();
        let expanded = history
            .expand(
                &json!({
                    "model": "fixture", "previous_response_id": "one", "input": "second",
                }),
                "/responses",
                "fixture",
            )
            .unwrap();
        assert_eq!(expanded["input"].as_array().unwrap().len(), 3);
        assert_eq!(expanded["input"][1]["encrypted_content"], "synthetic-state");
        assert!(expanded.get("instructions").is_none());
        assert!(expanded.get("previous_response_id").is_none());
        assert!(
            history
                .expand(
                    &json!({"previous_response_id": "one"}),
                    "/chat/completions",
                    "fixture"
                )
                .is_err()
        );
    }

    #[test]
    fn reads_change_lru_but_not_ttl_and_ancestors_are_not_required_by_children() {
        let start = Instant::now();
        let seconds = Arc::new(AtomicU64::new(0));
        let clock_seconds = Arc::clone(&seconds);
        let history = ResponseHistory::with_clock(
            AccountScope::new(Provider::Github, "fixture").unwrap(),
            HistoryLimits::default(),
            Arc::new(move || start + Duration::from_secs(clock_seconds.load(Ordering::SeqCst))),
        )
        .unwrap();
        history
            .remember(
                json!({"model": "fixture", "input": "first"}),
                record("one"),
                "/responses",
            )
            .unwrap();
        let second = history
            .expand(
                &json!({"previous_response_id": "one", "input": "next"}),
                "/responses",
                "fixture",
            )
            .unwrap();
        history
            .remember(
                json!({"model": "fixture", "input": second["input"]}),
                record("two"),
                "/responses",
            )
            .unwrap();
        history.discard("one").unwrap();
        assert!(
            history
                .expand(
                    &json!({"previous_response_id": "two", "input": "last"}),
                    "/responses",
                    "fixture"
                )
                .is_ok()
        );
        seconds.store(1799, Ordering::SeqCst);
        assert!(history.read("two").is_ok());
        seconds.store(1800, Ordering::SeqCst);
        assert_eq!(history.read("two").unwrap_err().status, 404);
    }

    #[test]
    fn limits_and_identifier_collisions_are_explicit() {
        let history = store(HistoryLimits {
            max_entries: 1,
            ..HistoryLimits::default()
        });
        let request = json!({"model": "fixture", "input": "one"});
        history
            .remember(request.clone(), record("one"), "/responses")
            .unwrap();
        assert!(
            history
                .remember(json!({"model": "different"}), record("one"), "/responses")
                .is_err()
        );
        history
            .remember(request, record("two"), "/responses")
            .unwrap();
        assert_eq!(history.read("one").unwrap_err().status, 404);
        assert_eq!(history.statistics().unwrap()["entries"], 1);
        let tiny = store(HistoryLimits {
            max_bytes: 1,
            ..HistoryLimits::default()
        });
        assert!(
            !tiny
                .remember(json!({"input": "large"}), record("one"), "/responses")
                .unwrap()
        );
        assert_eq!(tiny.statistics().unwrap()["entries"], 0);
    }

    #[test]
    fn rejected_continuation_does_not_refresh_recency() {
        let history = store(HistoryLimits {
            max_entries: 2,
            ..HistoryLimits::default()
        });
        let insert = |id| {
            history
                .remember(
                    json!({"model":"fixture", "input":"x"}),
                    record(id),
                    "/responses",
                )
                .unwrap()
        };
        assert!(insert("a") && insert("b"));
        let wrong = json!({"previous_response_id":"a", "input":"hello"});
        assert_eq!(
            history
                .expand(&wrong, "/responses", "other")
                .unwrap_err()
                .status,
            400
        );
        assert!(insert("c"));
        assert!(
            history.read("b").is_ok(),
            "a rejected lookup evicted a valid neighbor"
        );
        assert!(history.read("a").is_err());
    }

    #[test]
    fn oversize_cannot_disguise_an_id_collision() {
        let history = store(HistoryLimits {
            max_bytes: 512,
            ..HistoryLimits::default()
        });
        let insert = |id, size| {
            history.remember(json!({"input":"x".repeat(size)}), record(id), "/responses")
        };
        assert!(insert("a", 1).unwrap());
        assert!(!insert("b", 1024).unwrap());
        assert_eq!(insert("a", 1024).unwrap_err().status, 502);
        assert_eq!(history.read("a").unwrap().request["input"], "x");
    }

    #[test]
    fn byte_pressure_expiry_and_discard_charge_each_entry_exactly_once() {
        let start = Instant::now();
        let tick = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&tick);
        let request = |n| json!({"model":"m","input":"x".repeat(n)});
        let bytes = serde_json::to_vec(&HistoryEnvelope {
            request: &request(1),
            response: &record("a"),
            route: "/responses",
        })
        .unwrap()
        .len();
        let history = ResponseHistory::with_clock(
            AccountScope::new(Provider::Github, "fixture").unwrap(),
            HistoryLimits {
                max_bytes: 3 * bytes,
                max_entries: 5,
                ttl: Duration::from_secs(10),
            },
            Arc::new(move || start + Duration::from_secs(clock.load(Ordering::Relaxed))),
        )
        .unwrap();
        let insert = |id, n| {
            history
                .remember(request(n), record(id), "/responses")
                .unwrap()
        };
        let check = |n, size| {
            let stats = history.statistics().unwrap();
            assert_eq!(stats["entries"], n);
            assert_eq!(stats["serialized_bytes"], size);
        };
        assert!(insert("a", 1));
        tick.store(3, Ordering::Relaxed);
        assert!(insert("b", 1) && insert("c", 1));
        check(3, bytes * 3);
        assert!(insert("a", 1)); // Same ID and content: promote without renewing TTL.
        assert!(!insert("x", 2 * bytes + 2));
        check(3, bytes * 3);
        assert!(insert("d", bytes + 1)); // Needs two evictions; leave a and d.
        check(2, bytes * 3);
        assert!(history.read("b").is_err() && history.read("c").is_err());
        tick.store(10, Ordering::Relaxed);
        check(1, bytes * 2);
        assert!(!history.discard("a").unwrap());
        assert!(history.discard("d").unwrap());
        check(0, 0);
    }

    #[test]
    fn only_error_free_terminal_resources_can_displace_history() {
        let history = store(HistoryLimits {
            max_entries: 1,
            ..HistoryLimits::default()
        });
        let insert = |value| history.remember(json!({"model":"fixture"}), value, "/responses");
        let mut limited = record("limit");
        limited["status"] = json!("incomplete");
        assert!(insert(limited).unwrap());
        for status in ["incomplete", "completed"] {
            let mut failed = record("bad");
            failed["status"] = json!(status);
            failed["error"] = json!({"code":"upstream_error"});
            assert_eq!(insert(failed).unwrap_err().status, 502);
        }
        assert!(history.read("limit").is_ok());
        assert!(history.read("bad").is_err());
    }
}
