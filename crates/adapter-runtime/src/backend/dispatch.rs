//! Send exactly one HTTP request on the selected binding. Recovery, if eligible,
//! prepares a new body; it never changes the account, endpoint, or protocol.

use super::stream::preserve_rate_limit;
use super::{Backend, Binding, Prepared};
use crate::context::RequestContext;
use crate::rate_limit::{self, Limit};
use crate::transport;
use adapter_protocol::error::names_long_wait;
use adapter_protocol::{AdapterError, Result, Value};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{RequestBuilder, Response};

pub(super) enum Operation<'a> {
    Health(&'a Binding),
    Models(&'a Binding),
    Inference(&'a mut Prepared),
}

impl Operation<'_> {
    fn binding(&self) -> &Binding {
        match self {
            Self::Health(binding) | Self::Models(binding) => binding,
            Self::Inference(prepared) => &prepared.binding,
        }
    }

    /// What a 429 answer to this call limits, unless GitHub says it covers more.
    fn limit(&self) -> Limit {
        match self {
            Self::Health(_) | Self::Models(_) => Limit::Catalog,
            Self::Inference(prepared) => Limit::Model(prepared.route.model.clone()),
        }
    }

    fn request(&mut self, context: &RequestContext) -> Result<RequestBuilder> {
        let binding = self.binding();
        let path = match &*self {
            Self::Health(_) => "/",
            Self::Models(_) if binding.github() => "/models",
            Self::Models(_) => "/v1/models",
            Self::Inference(p) => match (binding.github(), p.native) {
                (true, true) => "/responses",
                (true, false) => "/chat/completions",
                (false, true) => "/v1/responses",
                (false, false) => "/v1/chat/completions",
            },
        };
        let url = transport::append_path(binding.endpoint(), path)?;
        let request = match self {
            Self::Health(_) | Self::Models(_) => binding
                .client()
                .get(url)
                .header(ACCEPT, "application/json")
                .timeout(transport::timeout(
                    context,
                    Some(transport::CONTROL_TIMEOUT),
                )?),
            Self::Inference(prepared) => {
                let body = std::mem::take(&mut prepared.outgoing.body);
                if body.is_empty() {
                    return Err(AdapterError::upstream(
                        "The inference request was already sent.",
                    ));
                }
                // Accept reflects the client request. GitHub may require a streaming
                // body even for JSON clients; native_value consumes either format.
                prepared
                    .binding
                    .client()
                    .post(url)
                    .header(
                        ACCEPT,
                        if prepared.kind.stream() {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .header(CONTENT_TYPE, "application/json")
                    .timeout(transport::timeout(context, None)?)
                    .body(body)
            }
        };
        self.authorize(request.header(ACCEPT_ENCODING, "identity"))
    }

    fn authorize(&self, mut request: RequestBuilder) -> Result<RequestBuilder> {
        let Binding::Github { auth, session } = self.binding() else {
            return Ok(request);
        };
        session.check()?;
        auth.cooldown.check(&self.limit())?;
        let mut initiator = "user";
        if let Self::Inference(prepared) = self {
            if !prepared.native {
                initiator = prepared.outgoing.initiator;
            }
            if prepared.outgoing.vision {
                request = request.header("Copilot-Vision-Request", "true");
            }
        }
        Ok(request
            .header(AUTHORIZATION, transport::bearer("Bearer", session.token())?)
            .header(
                "User-Agent",
                format!("GitHubCopilotChat/0.26.7 {}", transport::USER_AGENT),
            )
            .header("Copilot-Integration-Id", "vscode-chat")
            .header("Editor-Version", "vscode/1.137.0")
            .header("Editor-Plugin-Version", "copilot-chat/0.26.7")
            .header("Openai-Intent", "conversation-panel")
            .header("X-GitHub-Api-Version", "2025-04-01")
            .header("X-Vscode-User-Agent-Library-Version", "electron-fetch")
            .header("X-Request-Id", transport::request_id())
            .header("X-Initiator", initiator))
    }
}

impl Backend {
    pub(super) async fn open(
        &self,
        mut operation: Operation<'_>,
        context: &RequestContext,
    ) -> Result<Response> {
        context.check()?;
        let redaction = operation.binding().redaction();
        let result = async {
            let request = operation.request(context)?;
            let github = operation.binding().github();
            let provider = if github { "Personal Copilot" } else { "MAI" };
            let response = transport::send(request, context, provider).await?;
            if let Operation::Inference(prepared) = &mut operation {
                prepared
                    .trace
                    .set_request_id(response.headers(), &redaction);
            }
            if response.status().is_success() {
                return Ok(response);
            }
            let status = response.status().as_u16();
            if status == 401
                && let Binding::Github { auth, session } = operation.binding()
            {
                auth.invalidate(session)?;
            }
            if matches!(status, 401 | 403)
                && matches!(operation, Operation::Models(Binding::Github { .. }))
            {
                // A rejected catalog is authoritative even if its error body stalls.
                if let Ok(mut display) = self.display_catalog.write() {
                    *display = None;
                }
                context.check()?;
                return Err(upstream_error(status));
            }
            let error;
            let payload = if status == 429 {
                error = rate_limit::upstream(
                    response.headers(),
                    "The selected upstream returned HTTP 429.",
                );
                let hold = |limit| {
                    if let Binding::Github { auth, .. } = operation.binding() {
                        auth.cooldown.record(limit, error.retry_after);
                    }
                };
                // The details can stall or be cancelled. Hold what the headers say first.
                hold(operation.limit());
                let details = rate_limit::details(response, context).await?;
                if rate_limit::covers_account(&details) {
                    hold(Limit::Account);
                }
                details
            } else {
                error = upstream_error(status);
                match transport::read_json(
                    response,
                    context,
                    transport::AUTH_BYTES,
                    "Selected upstream",
                )
                .await
                {
                    Ok(details) => details,
                    // An unreadable body must not hide what the status says.
                    Err(_) => {
                        context.check()?;
                        Value::Null
                    }
                }
            };
            if let Operation::Inference(prepared) = operation
                && prepared.native
            {
                self.recovery.observe_failure(
                    &mut prepared.trace,
                    &prepared.route.model,
                    "http_error",
                    &payload,
                    &redaction,
                );
            }
            let error = error.described_by(&payload);
            let error = preserve_rate_limit(self.profile, &payload, error);
            Err(if github { error } else { behind_mai(error) })
        }
        .await;
        result.map_err(|error| redaction.error(error))
    }
}

fn upstream_error(status: u16) -> AdapterError {
    AdapterError::new(
        transport::error_status(status),
        "upstream_error",
        format!("The selected upstream returned HTTP {status}."),
    )
}

/// Unwrap an HTTP status embedded in an HTTP 500 upstream error message.
fn behind_mai(mut error: AdapterError) -> AdapterError {
    if error.status != 500 {
        return error;
    }
    let text = error.message.strip_prefix("Copilot API error (");
    let Some((status, reason)) = text.and_then(|text| text.split_once("): ")) else {
        return error;
    };
    let Ok(parsed) = status.parse::<u16>() else {
        return error;
    };
    let status = transport::error_status(parsed);
    let reason = reason.to_owned();
    let generic = matches!(
        error.code.as_str(),
        "internal_error" | "upstream_error" | "server_error"
    );
    if generic {
        error.code = match status {
            429 => "rate_limit_exceeded",
            400 if reason.starts_with("prompt token count of ") => "context_length_exceeded",
            _ => "upstream_error",
        }
        .to_owned();
    }
    error.status = status;
    let default_wait = (status == 429 && !names_long_wait(&reason)).then_some(5);
    error.retry_after = error.retry_after.or(default_wait);
    error.message = reason;
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behind_mai_unwraps_only_http_500_and_preserves_codes_and_waits() {
        for (code, message, status, expected_code, expected_message, wait) in [
            (
                "internal_error",
                "Copilot API error (429): Slow down.",
                429,
                "rate_limit_exceeded",
                "Slow down.",
                Some(5),
            ),
            (
                "internal_error",
                "Copilot API error (400): prompt token count of 300000 exceeds 272000",
                400,
                "context_length_exceeded",
                "prompt token count of 300000 exceeds 272000",
                None,
            ),
            (
                "server_error",
                "Copilot API error (504): Gateway timed out.",
                504,
                "upstream_error",
                "Gateway timed out.",
                None,
            ),
            (
                "upstream_error",
                "Copilot API error (429): Rate limit reached. Try again in 1800 seconds.",
                429,
                "rate_limit_exceeded",
                "Rate limit reached. Try again in 1800 seconds.",
                None,
            ),
            (
                "invalid_prompt",
                "Copilot API error (400): Prompt rejected.",
                400,
                "invalid_prompt",
                "Prompt rejected.",
                None,
            ),
            (
                "insufficient_quota",
                "Copilot API error (429): Out of quota.",
                429,
                "insufficient_quota",
                "Out of quota.",
                Some(5),
            ),
        ] {
            let actual = behind_mai(AdapterError::new(500, code, message));
            let mut expected = AdapterError::new(status, expected_code, expected_message);
            expected.retry_after = wait;
            assert_eq!(actual, expected, "{code}: {message}");
        }

        let mut outer_429 = AdapterError::new(
            429,
            "rate_limit_exceeded",
            "Copilot API error (429): Slow down.",
        );
        outer_429.retry_after = Some(1800);
        assert_eq!(behind_mai(outer_429.clone()), outer_429);

        let mut existing_wait =
            AdapterError::new(500, "internal_error", "Copilot API error (429): Slow down.");
        existing_wait.retry_after = Some(120);
        let unwrapped = behind_mai(existing_wait);
        assert_eq!(unwrapped.status, 429);
        assert_eq!(unwrapped.retry_after, Some(120));

        for malformed in [
            "Copilot API error (abc): detail",
            "Copilot API error (): detail",
            "Copilot API error (99999): detail",
        ] {
            let original = AdapterError::new(500, "internal_error", malformed);
            assert_eq!(behind_mai(original.clone()), original);
        }
    }
}
