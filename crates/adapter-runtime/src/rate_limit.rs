use crate::context::RequestContext;
use crate::transport;
use adapter_protocol::{AdapterError, Result, Value};
use reqwest::Response;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::json;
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

/// Owned by one Copilot account, not by a connection or a refreshable token.
#[derive(Default)]
pub(crate) struct Cooldown(Mutex<Option<Window>>);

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
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Window>> {
        self.0.lock().unwrap_or_else(|error| {
            tracing::error!("Recovering the last recorded Copilot rate limit");
            error.into_inner()
        })
    }

    pub(crate) fn record(&self, retry_after: Option<u64>) {
        let mut window = self.lock();
        let now = Instant::now();
        let seconds = retry_after.unwrap_or(1);
        if window
            .as_ref()
            .is_none_or(|old| seconds >= old.remaining(now))
        {
            *window = Some(Window {
                start: now,
                seconds,
            });
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if let Some(window) = self.lock().as_ref() {
            let remaining = window.remaining(Instant::now());
            if remaining > 0 {
                return Err(limited(
                    Some(remaining),
                    "GitHub rate-limited this account. No upstream request was sent.",
                ));
            }
        }
        Ok(())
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
        cooldown.record(Some(60));
        cooldown.record(None);
        cooldown.record(Some(0));
        let window = cooldown.lock();
        let window = window.as_ref().unwrap();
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
}
