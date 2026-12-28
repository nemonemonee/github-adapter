use serde_json::Value;
use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterError {
    pub status: u16,
    pub code: String,
    pub message: String,
    /// Validated HTTP Retry-After delay in whole seconds.
    pub retry_after: Option<u64>,
}

pub type Result<T> = std::result::Result<T, AdapterError>;

impl AdapterError {
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(400, "invalid_request_error", message)
    }

    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(502, "upstream_error", message)
    }

    /// Take the message from an upstream's error body, and the code if it is a
    /// plain name: a client decides by the code whether another try can help.
    pub fn described_by(mut self, body: &Value) -> Self {
        let error = body.get("error").filter(|error| error.is_object());
        let text = |key: &str| {
            error
                .and_then(|error| error.get(key))
                .or_else(|| body.get(key))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        if let Some(message) = text("message") {
            self.message = message.to_owned();
        }
        let plain = |code: &&str| {
            code.len() <= 128
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        };
        // Every rate limit has the same code here, with or without a body.
        if self.status != 429
            && let Some(code) = text("code").filter(plain)
        {
            self.code = match code {
                // Codex and Freehand know a full context only by OpenAI's name for it.
                "model_max_prompt_tokens_exceeded" => "context_length_exceeded",
                // Codex sits out, in silence, any wait that the text of this one names.
                // Under another name it tries five times and then shows the text.
                "rate_limit_exceeded" if names_long_wait(&self.message) => "rate_limited",
                code => code,
            }
            .to_owned();
        }
        self
    }
}

/// Whether a text like "Try again in 1800 seconds." or "Please try again in
/// 2m30s." asks for over a minute. Plain numbers without a unit are treated as
/// seconds.
pub fn names_long_wait(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let mut haystack = text.as_str();
    while let Some((_, wait)) = haystack.split_once("try again in") {
        if let Some((total_ms, sub_ms)) = parse_wait(wait) {
            return total_ms > 60_000 || (total_ms == 60_000 && sub_ms);
        }
        haystack = wait;
    }
    false
}

fn parse_wait(wait: &str) -> Option<(u64, bool)> {
    let mut rest = wait.trim_start();
    let mut total_ms = 0u64;
    let mut sub_ms = false;
    let mut parsed = false;

    while let Some((whole, frac, after_num)) = take_number(rest) {
        let after_space = after_num.trim_start();
        let unit_len = after_space
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        let (unit, tail) = after_space.split_at(unit_len);
        let unit_ms = match unit_millis(unit) {
            Some(ms) => ms,
            None if !parsed && unit.is_empty() && bare_seconds(after_space) => 1_000,
            None => break,
        };
        let (part_ms, part_sub_ms) = scaled_ms(whole, frac, unit_ms);
        total_ms = total_ms.saturating_add(part_ms);
        sub_ms |= part_sub_ms;
        parsed = true;
        if unit.is_empty() {
            break;
        }
        rest = next_component(unit, tail);
    }

    parsed.then_some((total_ms, sub_ms))
}

fn bare_seconds(after_space: &str) -> bool {
    let mut chars = after_space.chars();
    match chars.next() {
        None | Some('.' | ')' | ';' | '!' | '?') => true,
        Some(',') => {
            let tail = chars.as_str();
            tail.starts_with(char::is_whitespace)
                && tail
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|ch| !ch.is_ascii_digit())
        }
        _ => false,
    }
}

fn take_number(input: &str) -> Option<(u64, &str, &str)> {
    let whole_len = input.bytes().take_while(u8::is_ascii_digit).count();
    if whole_len == 0 {
        return None;
    }
    let (whole_str, mut rest) = input.split_at(whole_len);
    let mut whole = 0u64;
    for byte in whole_str.bytes() {
        whole = whole
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'));
    }
    if whole_len <= 3 {
        while let Some(after_comma) = rest.strip_prefix(',').filter(|tail| {
            let bytes = tail.as_bytes();
            bytes.len() >= 3
                && bytes[..3].iter().all(u8::is_ascii_digit)
                && !bytes.get(3).is_some_and(u8::is_ascii_digit)
        }) {
            for byte in after_comma.bytes().take(3) {
                whole = whole
                    .saturating_mul(10)
                    .saturating_add(u64::from(byte - b'0'));
            }
            rest = &after_comma[3..];
        }
    }
    let frac = if let Some(after_dot) = rest
        .strip_prefix('.')
        .filter(|tail| tail.as_bytes().first().is_some_and(u8::is_ascii_digit))
    {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        let (frac, tail) = after_dot.split_at(frac_len);
        rest = tail;
        frac
    } else {
        ""
    };
    Some((whole, frac, rest))
}

fn unit_millis(unit: &str) -> Option<u64> {
    match unit {
        "ms" | "millisecond" | "milliseconds" => Some(1),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1_000),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60_000),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3_600_000),
        "d" | "day" | "days" => Some(86_400_000),
        _ => None,
    }
}

fn scaled_ms(whole: u64, frac: &str, unit_ms: u64) -> (u64, bool) {
    let mut rem = 0u128;
    let mut scale = 1u128;
    let mut extra = false;
    for byte in frac.bytes() {
        let digit = u128::from(byte - b'0');
        if scale < 1_000_000_000 {
            rem = rem * 10 + digit;
            scale *= 10;
        } else if digit != 0 {
            extra = true;
        }
    }
    let num = rem * u128::from(unit_ms);
    let frac_ms = (num / scale) as u64;
    let total = whole.saturating_mul(unit_ms).saturating_add(frac_ms);
    (total, !num.is_multiple_of(scale) || extra)
}

fn next_component<'a>(unit: &str, tail: &'a str) -> &'a str {
    let abbreviated = matches!(
        unit,
        "ms" | "s" | "sec" | "secs" | "m" | "min" | "mins" | "h" | "hr" | "hrs"
    );
    let tail = if abbreviated {
        tail.strip_prefix('.').unwrap_or(tail)
    } else {
        tail
    };
    let next = tail.trim_start();
    let next = next.strip_prefix(',').map_or(next, str::trim_start);
    next.strip_prefix("and")
        .filter(|after| {
            after
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_whitespace)
        })
        .map_or(next, str::trim_start)
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AdapterError {}
