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
            // Codex and Freehand know a full context only by OpenAI's name for it.
            self.code = match code {
                "model_max_prompt_tokens_exceeded" => "context_length_exceeded",
                code => code,
            }
            .to_owned();
        }
        self
    }
}

impl fmt::Display for AdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AdapterError {}
