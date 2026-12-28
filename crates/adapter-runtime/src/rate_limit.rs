use crate::context::RequestContext;
use crate::transport;
use adapter_protocol::{AdapterError, Result, Value};
use reqwest::Response;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    let mut values = headers.get_all(RETRY_AFTER).iter();
    let value = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() || value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let date = httpdate::parse_http_date(value).ok()?;
    let delay = date.duration_since(now).unwrap_or_default();
    Some(delay.as_secs() + u64::from(delay.subsec_nanos() != 0))
}

pub(crate) fn upstream(headers: &HeaderMap, message: &str) -> AdapterError {
    limited(retry_after(headers, SystemTime::now()), message)
}

// The status and delay are authoritative at headers. Keep useful error details
// when available, but don't spend the caller's entire deadline waiting for them.
pub(crate) async fn details(response: Response, context: &RequestContext) -> Result<Value> {
    context.check()?;
    let mut read = context.child();
    let now = Instant::now();
    let remaining = context.deadline.saturating_duration_since(now);
    read.deadline = now + (remaining / 2).min(Duration::from_millis(100));
    match transport::read_json(response, &read, transport::AUTH_BYTES, "Selected upstream").await {
        Ok(payload) => Ok(payload),
        Err(error) if error.status == 499 => Err(error),
        Err(error) => {
            tracing::debug!(
                status = error.status,
                "Upstream HTTP 429 details unavailable"
            );
            Ok(json!({"error": {"code": "rate_limit_error"}}))
        }
    }
}

fn limited(seconds: Option<u64>, message: &str) -> AdapterError {
    let mut error = AdapterError::new(429, "rate_limit_exceeded", message);
    error.retry_after = seconds;
    error
}

/// What GitHub has limited, and so what has to wait.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Limit {
    /// Inference on one model.
    Model(String),
    /// Inference on every model.
    Account,
    Catalog,
    SignIn,
}

/// GitHub's session and weekly limits cover every model. Any other 429 speaks
/// for the model that was asked for: another one gets its own answer.
pub(crate) fn covers_account(details: &Value) -> bool {
    let error = details.get("error").unwrap_or(details);
    // GitHub's own clients allow for a suffix after a colon.
    let code = error["code"].as_str().unwrap_or("").split(':').next();
    matches!(
        code,
        Some("user_global_rate_limited" | "user_weekly_rate_limited")
    )
}

/// Owned by one Copilot account, not by a connection or a refreshable token.
#[derive(Default)]
pub(crate) struct Cooldown(Mutex<HashMap<Limit, Window>>);

struct Window {
    start: Instant,
    seconds: u64,
}

impl Window {
    fn remaining(&self, now: Instant) -> u64 {
        // Don't let an extreme upstream hint disable the adapter indefinitely.
        // While suppressing requests, still report the full remaining delay.
        let elapsed = now.duration_since(self.start);
        if elapsed >= Duration::from_secs(3600) {
            return 0;
        }
        self.seconds.saturating_sub(elapsed.as_secs())
    }
}

impl Cooldown {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Limit, Window>> {
        self.0.lock().unwrap_or_else(|error| {
            tracing::error!("Recovering the last recorded Copilot rate limit");
            error.into_inner()
        })
    }

    pub(crate) fn record(&self, limit: Limit, retry_after: Option<u64>) {
        let mut windows = self.lock();
        let now = Instant::now();
        let seconds = retry_after.unwrap_or(1);
        if windows
            .get(&limit)
            .is_none_or(|old| seconds >= old.remaining(now))
        {
            let start = now;
            windows.insert(limit, Window { start, seconds });
        }
    }

    pub(crate) fn remaining(&self, limit: &Limit) -> Duration {
        let windows = self.lock();
        let now = Instant::now();
        let seconds = windows.get(limit).map_or(0, |window| window.remaining(now));
        Duration::from_secs(seconds)
    }

    pub(crate) fn check(&self, limit: &Limit) -> Result<()> {
        let windows = self.lock();
        let now = Instant::now();
        let left = |limit| windows.get(limit).map_or(0, |window| window.remaining(now));
        let own = left(limit);
        let model = matches!(limit, Limit::Model(_));
        let account = if model { left(&Limit::Account) } else { 0 };
        let message = if model && own > account {
            "GitHub rate-limited this model. No upstream request was sent. Other models may still be available."
        } else {
            "GitHub rate-limited this account. No upstream request was sent."
        };
        match own.max(account) {
            0 => Ok(()),
            remaining => Err(limited(Some(remaining), message)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unambiguous_delays_or_http_dates_become_retry_hints() {
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let now = httpdate::parse_http_date(date).unwrap() - Duration::from_millis(1500);
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers, now), None);
        for (value, expected) in [
            ("0", Some(0)),
            (" 123 ", Some(123)),
            (date, Some(2)),
            ("Tue, 20 Oct 2015 07:28:00 GMT", Some(0)),
            ("", None),
            ("+1", None),
            ("1.2", None),
            ("-1", None),
            ("1, 2", None),
            ("18446744073709551616", None),
        ] {
            headers.insert(RETRY_AFTER, value.parse().unwrap());
            assert_eq!(retry_after(&headers, now), expected, "{value}");
        }
        headers.insert(RETRY_AFTER, "1".parse().unwrap());
        headers.append(RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(retry_after(&headers, now), None);
    }

    #[test]
    fn overlapping_limits_never_shorten_the_wait_and_expire_monotonically() {
        let cooldown = Cooldown::default();
        for hint in [Some(60), None, Some(0)] {
            cooldown.record(Limit::Catalog, hint);
        }
        let windows = cooldown.lock();
        let window = &windows[&Limit::Catalog];
        assert_eq!(
            window.remaining(window.start + Duration::from_millis(59_999)),
            1
        );
        assert_eq!(window.remaining(window.start + Duration::from_secs(60)), 0);
        let extreme = Window {
            start: window.start,
            seconds: u64::MAX,
        };
        assert_eq!(
            extreme.remaining(window.start + Duration::from_secs(3600)),
            0
        );
    }

    #[test]
    fn each_limit_holds_only_what_it_covers_and_the_longest_wait_wins() {
        let cooldown = Cooldown::default();
        let [busy, free] = ["busy", "free"].map(|id| Limit::Model(id.into()));
        let left = |limit| {
            let wait = cooldown.check(limit).err()?.retry_after?;
            Some(wait.next_multiple_of(10))
        };
        cooldown.record(busy.clone(), Some(90));
        assert_eq!((left(&busy), left(&free)), (Some(90), None));
        cooldown.record(Limit::Account, Some(30));
        assert_eq!((left(&busy), left(&free)), (Some(90), Some(30)));
        assert_eq!((left(&Limit::Catalog), left(&Limit::SignIn)), (None, None));
        cooldown.record(Limit::SignIn, Some(60));
        assert_eq!((left(&Limit::SignIn), left(&free)), (Some(60), Some(30)));
        assert_eq!(cooldown.remaining(&Limit::Catalog), Duration::ZERO);
        assert!(cooldown.remaining(&Limit::SignIn) > Duration::ZERO);
    }
}
