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

/// Whether a text like "Try again in 1800 seconds." asks for over a minute. The
/// unit doesn't matter: a wait given in milliseconds needs no exact timing.
fn names_long_wait(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let Some((_, wait)) = text.split_once("try again in") else {
        return false;
    };
    let digits = wait.trim_start().chars().take_while(char::is_ascii_digit);
    let number = digits.collect::<String>().parse::<u64>();
    number.is_ok_and(|number| number > 60)
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AdapterError {}
