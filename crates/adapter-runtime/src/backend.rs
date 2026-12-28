//! One selected provider/account, with owned transport, catalogs, and history.

#[cfg(test)]
mod catalog_tests;
mod dispatch;
mod messages;
mod models;
mod parity;
mod pipeline;
mod plan;
mod publication;
mod recovery;
mod request;
mod stream;

use crate::auth::{AuthClient, CopilotAuth, CopilotSession, Credential};
use crate::context::RequestContext;
use crate::history::{HistoryLimits, ResponseHistory};
use crate::selection::{AccountScope, Provider, SelectedRoute};
use crate::transport::{self, Redaction};
use adapter_protocol::chat::{chat_to_response, response_events};
use adapter_protocol::sse::SseEvent;
use adapter_protocol::{AdapterError, Result, Value, compaction};
use dispatch::Operation;
use models::Catalog;
use pipeline::Incoming;
use request::{Outgoing, RequestKind};
use reqwest::{Client, Response};
use serde_json::json;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use stream::{
    DirectChat, Mode, OutputBudget, ResourceUse, is_terminal, redacted_stream, resource_value,
    terminal_value, validate_chat_completion,
};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::time::Instant;
use url::Url;

pub use stream::EventStream;
pub(crate) use stream::{Frame, FrameError, FrameStream};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Profile {
    Standard,
    Freehand,
}

pub enum BackendConfig {
    /// Personal GitHub only, with native stateless Responses for Freehand.
    Freehand {
        credential: Credential,
    },
    Github {
        credential: Credential,
    },
    Mai {
        upstream: String,
        models_cache: PathBuf,
    },
}

pub struct Backend {
    profile: Profile,
    scope: AccountScope,
    source: Source,
    history: ResponseHistory,
    catalog: Mutex<Option<CachedCatalog>>,
    display_catalog: RwLock<Option<CachedCatalog>>,
    upstream: RwLock<String>,
    review_model: RwLock<Option<String>>,
    recovery: Arc<recovery::Recovery>,
}

enum Source {
    Github(Arc<CopilotAuth>),
    Mai {
        client: Client,
        endpoint: Url,
        models_cache: PathBuf,
    },
}

#[derive(Clone)]
struct CachedCatalog {
    endpoint: String,
    expires_at: Instant,
    catalog: Arc<Catalog>,
}

#[derive(Clone)]
enum Binding {
    Github {
        auth: Arc<CopilotAuth>,
        session: Arc<CopilotSession>,
    },
    Mai {
        client: Client,
        endpoint: Url,
    },
}

impl Binding {
    fn endpoint(&self) -> &Url {
        match self {
            Self::Github { session, .. } => &session.endpoint,
            Self::Mai { endpoint, .. } => endpoint,
        }
    }

    fn client(&self) -> &Client {
        match self {
            Self::Github { session, .. } => &session.client,
            Self::Mai { client, .. } => client,
        }
    }

    fn redaction(&self) -> Redaction {
        match self {
            Self::Github { auth, session } => {
                Redaction::new(&[auth.credential.token(), session.token()])
            }
            Self::Mai { .. } => Redaction::default(),
        }
    }

    fn github(&self) -> bool {
        matches!(self, Self::Github { .. })
    }

    fn route_key(&self, native: bool) -> String {
        format!(
            "{}|{}",
            transport::endpoint_name(self.endpoint()),
            if native {
                "/responses"
            } else {
                "/chat/completions"
            }
        )
    }
}

struct Prepared {
    kind: RequestKind,
    trace: recovery::Trace,
    reply: plan::ReplyPolicy,
    // Stateless native requests retain a transcript only while replay is possible.
    request: Option<Value>,
    outgoing: Outgoing,
    binding: Binding,
    route: SelectedRoute,
    history_route: String,
    native: bool,
}

impl fmt::Debug for Backend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Backend")
            .field("health", &self.health())
            .finish_non_exhaustive()
    }
}

impl Backend {
    pub async fn connect(config: BackendConfig, ctx: RequestContext) -> Result<Arc<Self>> {
        let _guard = ctx.cancel_on_drop();
        ctx.check()?;
        match config {
            BackendConfig::Github { credential } => {
                Self::github(Profile::Standard, credential, AuthClient::new()?, &ctx).await
            }
            BackendConfig::Freehand { credential } => {
                Self::github(Profile::Freehand, credential, AuthClient::new()?, &ctx).await
            }
            BackendConfig::Mai {
                upstream,
                models_cache,
            } => {
                let endpoint = transport::endpoint(&upstream)?;
                let name = transport::endpoint_name(&endpoint);
                let scope = AccountScope::new(Provider::Mai, name.clone())?;
                let backend = Arc::new(Self {
                    history: ResponseHistory::new(scope.clone(), HistoryLimits::default())?,
                    scope,
                    profile: Profile::Standard,
                    source: Source::Mai {
                        client: transport::client(transport::loopback(&endpoint))?,
                        endpoint,
                        models_cache,
                    },
                    catalog: Mutex::new(None),
                    display_catalog: RwLock::new(None),
                    upstream: RwLock::new(name),
                    review_model: RwLock::new(None),
                    recovery: Arc::default(),
                });
                let binding = backend.binding(&ctx).await?;
                let response = backend.open(Operation::Health(&binding), &ctx).await?;
                let health = transport::read_json(
                    response,
                    &ctx,
                    transport::HEALTH_BYTES,
                    "MAI proxy health check",
                )
                .await?;
                if health.get("message").and_then(Value::as_str)
                    != Some("MAI LLM Proxy server is running")
                {
                    return Err(AdapterError::upstream(
                        "Configured upstream is not the MAI LLM Proxy.",
                    ));
                }
                backend.models(&ctx, false).await?;
                Ok(backend)
            }
        }
    }

    async fn github(
        profile: Profile,
        credential: Credential,
        http: AuthClient,
        context: &RequestContext,
    ) -> Result<Arc<Self>> {
        let credential = http
            .verify(credential.token(), Some(&credential.login), context)
            .await?;
        let scope = AccountScope::new(Provider::Github, credential.login.clone())?;
        let backend = Arc::new(Self {
            history: ResponseHistory::new(scope.clone(), HistoryLimits::default())?,
            scope,
            profile,
            source: Source::Github(Arc::new(CopilotAuth::new(credential, http))),
            catalog: Mutex::new(None),
            display_catalog: RwLock::new(None),
            upstream: RwLock::new("https://api.githubcopilot.com".into()),
            review_model: RwLock::new(None),
            recovery: Arc::default(),
        });
        backend.models(context, false).await?;
        Ok(backend)
    }

    pub fn scope(&self) -> &AccountScope {
        &self.scope
    }
    pub fn history(&self) -> &ResponseHistory {
        &self.history
    }

    pub fn health(&self) -> Value {
        let (provider, account) = match &self.source {
            Source::Github(auth) => (
                "github",
                json!(Redaction::new(&[auth.credential.token()]).text(&auth.credential.login)),
            ),
            Source::Mai { .. } => ("mai", Value::Null),
        };
        json!({
            "status": "ok", "message": "GitHub Adapter is running",
            "profile": match self.profile { Profile::Freehand => "freehand", Profile::Standard => "standard" },
            "application": "github-adapter", "version": "2.0", "engine": "rust",
            "build_version": env!("CARGO_PKG_VERSION"),
            "response_failures": self.recovery.snapshot(),
            "encrypted_state_recovery": self.recovery.enabled(),
            "provider": provider, "account": account,
            "upstream": self.upstream.read().map(|upstream| upstream.clone()).unwrap_or_else(|_| "unavailable".into()),
        })
    }

    /// Codex sits out any Retry-After without saying why, so a long one looks
    /// like a hang. Put it in the message instead: the turn ends, and the person
    /// can pick another model. OpenAI's own library obeys a minute at most, too.
    /// Claude Code ends the turn at a longer hint by itself, and without one it
    /// tries ten more times. Freehand shows the wait and can stop it.
    pub(crate) fn end_long_wait(&self, mut error: AdapterError, anthropic: bool) -> AdapterError {
        if self.profile == Profile::Standard
            && let Some(delay) = error.retry_after.filter(|delay| *delay > 60)
        {
            let wait = match delay.div_ceil(60) {
                minutes if minutes <= 120 => format!("{minutes} minutes"),
                minutes => format!("{} hours", minutes.div_ceil(60)),
            };
            let reason = error.message.trim_end_matches('.');
            error.message = format!("{reason}. The advised wait is {wait}.");
            error.retry_after = anthropic.then_some(delay);
        }
        error
    }

    fn redact(&self, error: AdapterError) -> AdapterError {
        match &self.source {
            Source::Github(auth) => Redaction::new(&[auth.credential.token()]).error(error),
            Source::Mai { .. } => error,
        }
    }

    async fn binding(&self, context: &RequestContext) -> Result<Binding> {
        context.check()?;
        let binding = match &self.source {
            Source::Github(auth) => Binding::Github {
                auth: auth.clone(),
                session: auth.session(context).await.inspect_err(|error| {
                    if matches!(error.status, 401 | 403)
                        && let Ok(mut display) = self.display_catalog.write()
                    {
                        *display = None;
                    }
                })?,
            },
            Source::Mai {
                client, endpoint, ..
            } => Binding::Mai {
                client: client.clone(),
                endpoint: endpoint.clone(),
            },
        };
        let name = binding
            .redaction()
            .text(&transport::endpoint_name(binding.endpoint()));
        let mut upstream = self.upstream.write().map_err(|_| {
            AdapterError::new(
                500,
                "backend_unavailable",
                "The selected backend state is unavailable.",
            )
        })?;
        if *upstream != name
            && let Ok(mut display) = self.display_catalog.write()
        {
            *display = None;
        }
        *upstream = name;
        Ok(binding)
    }

    async fn read_cache(&self, context: &RequestContext) -> Result<Value> {
        let Source::Mai { models_cache, .. } = &self.source else {
            return Err(AdapterError::new(
                500,
                "invalid_operation",
                "GitHub catalogs never read the Codex cache.",
            ));
        };
        let raw = context
            .bounded(async {
                let file = tokio::fs::File::open(models_cache).await.map_err(|_| {
                    AdapterError::upstream("The configured MAI model cache could not be opened.")
                })?;
                if !file
                    .metadata()
                    .await
                    .map_err(|_| {
                        AdapterError::upstream("The MAI model cache could not be inspected.")
                    })?
                    .is_file()
                {
                    return Err(AdapterError::upstream(
                        "The MAI model cache must be a regular file.",
                    ));
                }
                let mut raw = Vec::new();
                file.take(transport::CACHE_BYTES as u64 + 1)
                    .read_to_end(&mut raw)
                    .await
                    .map_err(|_| {
                        AdapterError::upstream("The configured MAI model cache could not be read.")
                    })?;
                Ok(raw)
            })
            .await?;
        adapter_protocol::json::decode(&raw, transport::CACHE_BYTES).map_err(|_| {
            AdapterError::upstream("The MAI model cache contains malformed or oversized JSON.")
        })
    }

    async fn models(
        &self,
        context: &RequestContext,
        force: bool,
    ) -> Result<(Arc<Catalog>, Binding)> {
        let binding = self.binding(context).await?;
        let redaction = binding.redaction();
        let result = async {
            let endpoint = transport::endpoint_name(binding.endpoint());
            let mut cached = context
                .bounded(async { Ok(self.catalog.lock().await) })
                .await?;
            if !force
                && let Some(cached) = cached.as_ref().filter(|cached| {
                    cached.endpoint == endpoint && Instant::now() < cached.expires_at
                })
            {
                return Ok((cached.catalog.clone(), binding.clone()));
            }
            let previous = cached.take().filter(|known| known.endpoint == endpoint);
            let catalog = async {
                let cache = if binding.github() {
                    None
                } else {
                    Some(self.read_cache(context).await?)
                };
                let response = self.open(Operation::Models(&binding), context).await?;
                if transport::content_type(&response)? == "text/event-stream" {
                    return Err(AdapterError::upstream(
                        "The selected provider returned a stream instead of a JSON model list.",
                    ));
                }
                let payload = transport::read_json(
                    response,
                    context,
                    transport::MODEL_BYTES,
                    "Model discovery",
                )
                .await?;
                Ok(Arc::new(match &self.source {
                    Source::Github(auth) => {
                        models::github(self.profile, payload, &auth.credential.login)?
                    }
                    Source::Mai { .. } => models::mai(
                        cache.ok_or_else(|| {
                            AdapterError::upstream("The MAI model cache is missing.")
                        })?,
                        payload,
                    )?,
                }))
            }
            .await
            .inspect_err(|error| {
                if matches!(error.status, 401 | 403)
                    && let Ok(mut display) = self.display_catalog.write()
                {
                    *display = None;
                }
            });
            let (catalog, ttl) = match (catalog, &binding) {
                (Ok(catalog), _) => (catalog, Duration::from_secs(300)),
                // A limit on the list does not limit the models it names.
                (Err(error), Binding::Github { auth, .. }) if error.status == 429 && !force => {
                    let known = previous.or_else(|| {
                        self.display_catalog
                            .read()
                            .ok()
                            .and_then(|display| display.clone())
                            .filter(|known| known.endpoint == endpoint)
                    });
                    let Some(known) = known else {
                        return Err(error);
                    };
                    let limit = crate::rate_limit::Limit::Catalog;
                    let wait = auth.cooldown.remaining(&limit);
                    let ttl = wait.clamp(Duration::from_secs(1), Duration::from_secs(300));
                    (known.catalog, ttl)
                }
                (Err(error), _) => return Err(error),
            };
            let fresh = CachedCatalog {
                endpoint,
                expires_at: Instant::now() + ttl,
                catalog: catalog.clone(),
            };
            if let Ok(mut display) = self.display_catalog.write() {
                *display = Some(fresh.clone());
            }
            *cached = Some(fresh);
            Ok((catalog, binding))
        }
        .await;
        result.map_err(|error| redaction.error(error))
    }

    pub async fn model_catalog(&self, ctx: &RequestContext) -> Result<Value> {
        let has_previous = self.scope.provider == Provider::Github
            && self
                .display_catalog
                .read()
                .is_ok_and(|display| display.is_some());
        let mut refresh = ctx.child();
        let _guard = refresh.cancel_on_drop();
        if has_previous {
            refresh.deadline = refresh
                .deadline
                .min(Instant::now() + Duration::from_millis(1500));
        }
        match self
            .models(&refresh, self.scope.provider == Provider::Mai)
            .await
        {
            Ok((catalog, _)) => Ok(catalog.value.clone()),
            Err(error) => {
                ctx.check()?;
                if self.scope.provider == Provider::Github
                    && (500..600).contains(&error.status)
                    && let Some(previous) = self
                        .display_catalog
                        .read()
                        .ok()
                        .and_then(|display| display.clone())
                        .filter(|cached| {
                            self.upstream
                                .read()
                                .is_ok_and(|endpoint| *endpoint == cached.endpoint)
                        })
                {
                    // This fallback is only the model-picker display. Its expired
                    // entry cannot authorize inference or move to a new endpoint.
                    let mut value = previous.catalog.value.clone();
                    value["catalog_source"] = json!("last_known_good");
                    value["catalog_stale"] = json!(true);
                    return Ok(value);
                }
                Err(self.redact(error))
            }
        }
    }

    async fn complete_prepared(
        &self,
        prepared: &mut Prepared,
        ctx: &RequestContext,
    ) -> Result<Value> {
        let redaction = prepared.binding.redaction();
        let result = async {
            let response = self.open(Operation::Inference(prepared), ctx).await?;
            let response = if prepared.native {
                self.native_value(response, ctx, prepared).await?
            } else {
                if transport::content_type(&response)? == "text/event-stream" {
                    return Err(AdapterError::upstream(
                        "Copilot returned a stream instead of a buffered Chat completion.",
                    ));
                }
                chat_to_response(
                    &transport::read_json(
                        response,
                        ctx,
                        transport::INFERENCE_BYTES,
                        "Chat completion",
                    )
                    .await?,
                    prepared.request()?,
                )?
            };
            if matches!(response["status"].as_str(), Some("queued" | "in_progress")) {
                return Ok(response);
            }
            self.retain(prepared, response, ctx)
        }
        .await;
        result.map_err(|error| redaction.error(error))
    }

    async fn native_value(
        &self,
        response: Response,
        context: &RequestContext,
        prepared: &mut Prepared,
    ) -> Result<Value> {
        if transport::content_type(&response)? != "text/event-stream" {
            let mut value = transport::read_json(
                response,
                context,
                transport::INFERENCE_BYTES,
                "Native Responses",
            )
            .await?;
            if value.get("error").is_some_and(|error| !error.is_null()) {
                self.recovery.observe_failure(
                    &mut prepared.trace,
                    &prepared.route.model,
                    "response.failed",
                    &value,
                    &prepared.binding.redaction(),
                );
                let error = AdapterError::upstream("The native response failed.");
                let error = error.described_by(&value);
                return Err(stream::preserve_rate_limit(self.profile, &value, error));
            }
            prepared.trace.observe_json(&value);
            let compacting = prepared.kind == RequestKind::Compaction;
            let absent_status = compacting && value.get("status").is_none();
            if absent_status {
                value["status"] = json!("completed");
            }
            let mut value = resource_value(
                value,
                if !compacting && self.scope.provider == Provider::Mai && prepared.reply.background
                {
                    ResourceUse::Background
                } else {
                    ResourceUse::Inference
                },
            )?;
            if !compacting && self.scope.provider == Provider::Mai {
                parity::published_id(&value)?;
            }
            if absent_status {
                value
                    .as_object_mut()
                    .ok_or_else(|| AdapterError::upstream("Invalid compaction resource."))?
                    .remove("status");
            }
            return Ok(value);
        }
        let mut incoming = Incoming::new(
            response,
            Mode::native(self.profile, false),
            context,
            "Native Responses",
        )?;
        let mut terminal = None;
        while let Some(events) = incoming
            .next_batch(&self.recovery, prepared, context)
            .await?
        {
            for event in events {
                if is_terminal(&event) {
                    terminal = Some(terminal_value(event)?);
                }
            }
        }
        terminal.ok_or_else(|| {
            AdapterError::upstream("The native stream ended without a terminal response.")
        })
    }

    pub(crate) async fn response_frames(
        self: Arc<Self>,
        payload: Value,
        ctx: RequestContext,
    ) -> Result<FrameStream> {
        let guard = ctx.cancel_on_drop();
        let mut prepared = self
            .prepare(payload, RequestKind::Responses { stream: true }, &ctx)
            .await?;
        if prepared.native {
            let incoming = match self.native_stream(&mut prepared, &ctx).await {
                Ok(incoming) => incoming,
                Err(error) if self.recovery.retry(&mut prepared, &error)? => {
                    self.native_stream(&mut prepared, &ctx).await?
                }
                Err(error) => return Err(error),
            };
            return Ok(self.pipeline(prepared, incoming, ctx, guard));
        }

        // Preflight the translation before dispatch. Only Chat may fall back
        // to a complete JSON resource on a streaming request.
        let mode = Mode::bridge(prepared.request()?)?;
        let redaction = prepared.binding.redaction();
        let response = self.open(Operation::Inference(&mut prepared), &ctx).await?;
        if transport::content_type(&response)? != "text/event-stream" {
            let completion = transport::read_json(
                response,
                &ctx,
                transport::INFERENCE_BYTES,
                "Chat completion",
            )
            .await
            .map_err(|error| redaction.error(error))?;
            let converted = chat_to_response(&completion, prepared.request()?)
                .map_err(|error| redaction.error(error))?;
            let events = response_events(&converted).map_err(|error| redaction.error(error))?;
            let stream: FrameStream = Box::pin(async_stream::try_stream! {
                let _guard = guard;
                let mut budget = OutputBudget::default();
                for event in events {
                    ctx.check()?;
                    yield self.retain_event(&mut prepared, event, &mut budget, &ctx)?;
                }
            });
            return Ok(redacted_stream(stream, redaction));
        }
        let incoming = Incoming::new(response, mode, &ctx, "Responses stream")
            .map_err(|error| redaction.error(error))?;
        Ok(self.pipeline(prepared, incoming, ctx, guard))
    }

    pub async fn complete_chat(&self, payload: Value, ctx: RequestContext) -> Result<Value> {
        let _guard = ctx.cancel_on_drop();
        let mut prepared = self
            .prepare(payload, RequestKind::Chat { stream: false }, &ctx)
            .await
            .map_err(|error| self.redact(error))?;
        let redaction = prepared.binding.redaction();
        let result = async {
            let response = self.open(Operation::Inference(&mut prepared), &ctx).await?;
            if transport::content_type(&response)? == "text/event-stream" {
                return Err(AdapterError::upstream(
                    "The selected upstream returned a stream instead of a Chat completion.",
                ));
            }
            let value = transport::read_json(
                response,
                &ctx,
                transport::INFERENCE_BYTES,
                "Chat completion",
            )
            .await?;
            validate_chat_completion(&value)?;
            Ok(value)
        }
        .await;
        result.map_err(|error| redaction.error(error))
    }

    pub async fn stream_chat(
        self: Arc<Self>,
        payload: Value,
        ctx: RequestContext,
    ) -> Result<EventStream> {
        Ok(stream::events(self.chat_frames(payload, ctx).await?))
    }

    pub(crate) async fn chat_frames(
        self: Arc<Self>,
        payload: Value,
        ctx: RequestContext,
    ) -> Result<FrameStream> {
        let guard = ctx.cancel_on_drop();
        let mut prepared = self
            .prepare(payload, RequestKind::Chat { stream: true }, &ctx)
            .await
            .map_err(|error| self.redact(error))?;
        let response = self.open(Operation::Inference(&mut prepared), &ctx).await?;
        if transport::content_type(&response)? != "text/event-stream" {
            return Err(AdapterError::upstream(
                "The selected upstream did not return a Chat event stream.",
            ));
        }
        let incoming = Incoming::new(
            response,
            Mode::Direct(DirectChat::default()),
            &ctx,
            "Chat stream",
        )
        .map_err(|error| prepared.binding.redaction().error(error))?;
        Ok(self.pipeline(prepared, incoming, ctx, guard))
    }

    pub async fn compact_responses(&self, payload: Value, ctx: RequestContext) -> Result<Value> {
        let _guard = ctx.cancel_on_drop();
        let mut prepared = self
            .prepare(payload, RequestKind::Compaction, &ctx)
            .await
            .map_err(|error| self.redact(error))?;
        let redaction = prepared.binding.redaction();
        let result = async {
            let response = self.open(Operation::Inference(&mut prepared), &ctx).await?;
            compaction::response(&self.native_value(response, &ctx, &mut prepared).await?)
        }
        .await;
        result.map_err(|error| redaction.error(error))
    }
}

#[cfg(test)]
mod tests;
