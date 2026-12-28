//! One owned request, one selected route. No HTTP work after catalog selection.

use super::models::{self, Catalog, Model};
use super::request::{self, Outgoing, RequestKind};
use super::{Backend, Binding, Prepared, Profile};
use crate::context::RequestContext;
use crate::selection::{Provider, SelectedRoute};
use adapter_protocol::chat::responses_to_chat;
use adapter_protocol::{AdapterError, Result, Value, compaction};
use serde_json::json;

/// Client controls survive provider-specific mutations, not a copy of the client body.
pub(super) struct ReplyPolicy {
    pub store: bool,
    pub previous: Value,
    pub background: bool,
}

impl ReplyPolicy {
    fn capture(payload: &Value, kind: RequestKind, profile: Profile) -> Self {
        Self {
            store: profile == Profile::Standard
                && matches!(kind, RequestKind::Responses { .. })
                && payload["store"] != false,
            previous: payload["previous_response_id"].clone(),
            background: payload["background"] == true,
        }
    }
}

impl Backend {
    pub(super) async fn prepare(
        &self,
        payload: Value,
        kind: RequestKind,
        context: &RequestContext,
    ) -> Result<Prepared> {
        context.check()?;
        // Local shape errors must not trigger even credential or catalog refreshes.
        request::validate_shape(&payload, kind, self.scope.provider)?;
        if self.profile == Profile::Freehand
            && (payload["store"] == true || !payload["previous_response_id"].is_null())
        {
            return Err(AdapterError::invalid(
                "Freehand replays its own transcript. Use store:false without previous_response_id, or use github mode for adapter history.",
            ));
        }
        let (catalog, binding) = self.models(context, false).await?;
        let redaction = binding.redaction();
        self.plan(payload, kind, &catalog, binding)
            .map_err(|error| redaction.error(error))
    }

    fn plan(
        &self,
        mut request: Value,
        kind: RequestKind,
        catalog: &Catalog,
        binding: Binding,
    ) -> Result<Prepared> {
        let github = self.scope.provider == Provider::Github;
        let requested = request["model"]
            .as_str()
            .ok_or_else(|| AdapterError::invalid("Missing model ID."))?;
        let review = self.profile == Profile::Standard && requested == "codex-auto-review";
        if review && kind.is_chat() {
            return Err(AdapterError::invalid(
                "Auto-review requires Responses, not direct Chat.",
            ));
        }
        let alias = match (github, kind.is_chat(), requested) {
            (false, false, "gpt-5.6-sol-max") => Some("gpt-5.6-sol"),
            (false, false, "gpt-5.6-luna-max") => Some("gpt-5.6-luna"),
            _ => None,
        };
        let review_target = review
            .then(|| self.review_target(catalog, github))
            .transpose()?;
        let tier = &request["service_tier"];
        if self.profile == Profile::Freehand
            && !tier.is_null()
            && tier != "auto"
            && tier != "default"
        {
            return Err(AdapterError::invalid(
                "Unsupported service_tier for Freehand; use default or auto.",
            ));
        }
        let model = models::select(
            catalog,
            review_target.as_deref().or(alias).unwrap_or(requested),
            if review { &Value::Null } else { tier },
            github,
        )?;
        if kind.is_chat() && github && !model.direct_chat() {
            return Err(AdapterError::invalid(
                "This model does not advertise the Chat Completions endpoint.",
            ));
        }
        let native = !kind.is_chat() && (!github || model.native());
        if kind == RequestKind::Compaction && !native {
            return Err(AdapterError::invalid(
                "Compaction requires a model with native Responses support.",
            ));
        }

        let reply = ReplyPolicy::capture(&request, kind, self.profile);
        let history_route = binding.route_key(native);
        // MAI owns remote continuation. Only personal Responses replay local history.
        if github && !kind.is_chat() {
            self.history
                .expand_in_place(&mut request, &history_route, &model.id)?;
        }
        request["model"] = json!(model.id);
        if review && let Some(fields) = request.as_object_mut() {
            fields.remove("service_tier");
        }
        request::remove_unsupported_image_tools(&mut request)?;
        if github {
            request::github_controls(&mut request, model, kind)?;
            // Freehand Responses asks for parallel calls by default, even on
            // single-tool models. Keep explicitly disabled calls disabled.
            if self.profile == Profile::Freehand
                && !model.supports_parallel()
                && request["parallel_tool_calls"] == true
            {
                request["parallel_tool_calls"] = Value::Bool(false);
            }
        } else if alias.is_some() {
            request["reasoning"]["effort"] = json!("max");
            request::cap_tokens(&mut request, "max_output_tokens", Some(128_000))?;
        }
        for key in kind.token_fields() {
            request::cap_tokens(&mut request, key, model.output_limit)?;
        }
        if kind == RequestKind::Compaction {
            compaction::prepare(&mut request)?;
        } else {
            request["stream"] = json!((native && github) || kind.stream());
        }
        let bridge = !native && !kind.is_chat();
        let outgoing = if bridge {
            bridge_body(&request, model, kind.stream())?
        } else {
            Outgoing::encode(&request, github)?
        };
        // Freehand replays its own history. Release stateless transcripts before
        // inference unless an opted-in recovery still needs the original input.
        let retry = self.recovery.candidate(
            &request,
            github && native && matches!(kind, RequestKind::Responses { .. }),
        );
        let keep = reply.store || bridge || retry;
        Ok(Prepared {
            kind,
            trace: self.recovery.trace(retry),
            reply,
            request: keep.then_some(request),
            outgoing,
            binding,
            route: SelectedRoute {
                scope: self.scope.clone(),
                model: model.id.clone(),
            },
            history_route,
            native,
        })
    }
}

fn bridge_body(request: &Value, model: &Model, stream: bool) -> Result<Outgoing> {
    let mut chat = responses_to_chat(request, stream)?;
    if !model.vendor.eq_ignore_ascii_case("openai") {
        let fields = chat
            .as_object_mut()
            .ok_or_else(|| AdapterError::invalid("Invalid translated Chat request."))?;
        if let Some(tokens) = fields.remove("max_completion_tokens") {
            fields.insert("max_tokens".into(), tokens);
        }
    }
    Outgoing::encode(&chat, true)
}
