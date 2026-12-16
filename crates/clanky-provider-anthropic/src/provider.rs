//! Anthropic provider logic: protocol messages ⇄ the Anthropic Messages API
//! (SSE-streaming by default; a `stream = false` entry in `sampling` takes
//! the one-shot `post_message` path). Auth is [`crate::backend::AuthMode`]
//! (M11c):
//!
//! - **API key** (`ANTHROPIC_API_KEY`, checked per request): the documented
//!   third-party surface — `x-api-key` headers, no refresh, no expiry. An
//!   explicit env var wins over the credential store, the same way a CLI
//!   flag wins over settings (user's choice, not the program's).
//! - **OAuth** otherwise: credentials come from the on-disk store
//!   (`~/.clanky/providers/anthropic/credentials.json`, written by the
//!   `login` subcommand) and are refreshed automatically before expiry —
//!   including mid-session: an access token lives ~8 h, so a long-running
//!   session drops an expired in-process token and refreshes from the store
//!   rather than reusing the one it started with. A 401 from the API is
//!   also authoritative (a token can be revoked or expire server-side
//!   before our local `expires_at`): the rejected token is dropped and
//!   replaced by a re-`login`'d store token or a refresh, and the request
//!   retried once. A failed refresh surfaces as an actionable `auth` error
//!   — the refresh token is finite, so "login expired" will be the most
//!   common failure.

use std::cell::RefCell;

use clanky_protocol::{
    CancelFlag, Capabilities, ChatDone, ChatRequest, ChunkPayload, Error, ErrorCode, FinishReason,
    Handler, ModelInfo, PluginInfo, Sampling,
};
use serde_json::Value;

use crate::adapter;
use crate::auth::{self, Credentials};
use crate::backend::AuthMode;
use crate::oauth::{self, OAuthError};

/// Whether the request body ends up asking for a stream: the user's
/// `stream` entry in `sampling` wins over the provider's streaming default
/// (invariant: a user-supplied value is authoritative — this decides which
/// transport `chat` uses, so it must match what `build_request_body` puts
/// on the wire; `sampling` is an open JSON map and any non-`true` value
/// there means "do not stream").
fn wants_stream(sampling: Option<&Sampling>) -> bool {
    match sampling.and_then(|s| s.get("stream")) {
        Some(Value::Bool(false)) | Some(Value::Null) => false,
        // Absent, or any other value the backend will judge on its own
        // merits (a string, a number, …): the provider default is streaming.
        _ => true,
    }
}

/// Provider name reported at handshake.
pub const PROVIDER_NAME: &str = "anthropic";
/// Messages API base URL (paths are joined onto this).
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// Beta features the OAuth surface requires (exact string spike-captured).
pub const OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20";
/// `anthropic-version` header value (spike-confirmed: required).
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// User agent presented to the OAuth surface (keep fresh; Pi pins 2.1.280).
pub const CLAUDE_CLI_VERSION: &str = "2.1.280";

/// Dollars-per-million-tokens hints for the cost display, from the live
/// catalog when present. Only the ones we can name confidently.
const MODEL_PRICING: &[(&str, f64, f64)] = &[
    // (id substring, input $/Mtok, output $/Mtok) — public list prices.
    ("claude-opus", 5.0, 25.0),
    ("claude-sonnet", 2.0, 10.0),
    ("claude-haiku", 0.1, 0.5),
    ("claude-fable", 10.0, 50.0),
];

/// Anthropic provider, generic over the HTTP backend so tests can inject
/// canned responses. The concrete blocking-HTTP instance is [`crate::Anthropic`].
pub struct AnthropicProvider<B: crate::backend::Backend> {
    backend: B,
    base_url: String,
    /// Advertised default model (handshake hint for pickers).
    default_model: Option<String>,
    /// Set by the plugin runtime (spec §7); checked between SSE events so a
    /// cancel stops generation at the next event boundary. A cancel during a
    /// single blocked read is covered by the client's kill fallback.
    cancel: CancelFlag,
    /// The *loaded* failure, if the last load found no usable credentials
    /// (`Some(Err)`): a failed load is not re-attempted per request, but
    /// it is cheap to re-check the disk store for a later `login` (see
    /// `current_credentials`). Live credentials live in
    /// `session_credentials` instead, so the disk stays authoritative.
    credentials: RefCell<Option<Result<Credentials, Error>>>,
    /// Live credentials obtained this process (a fresh load or a
    /// successful in-place refresh); checked before the disk. Used only
    /// while unexpired: past expiry they are dropped and re-resolved (see
    /// `current_credentials`), so a long-running session keeps refreshing
    /// instead of pinning the token it started with.
    session_credentials: RefCell<Option<Credentials>>,
    /// Test-only introspection (set by `provider::tests`): the refresh
    /// tokens `oauth::refresh` was called with, in order.
    #[cfg(test)]
    refresh_tokens_offered: Option<std::rc::Rc<RefCell<Vec<String>>>>,
    /// Credential source (defaults to the on-disk store; injectable in
    /// tests). `None` models "no usable credentials".
    loader: CredentialLoader,
    /// API-key source (defaults to `$ANTHROPIC_API_KEY`; injectable in
    /// tests). Checked first, per request. `None` means "no key".
    key_loader: KeyLoader,
    /// Persists refreshed credentials (defaults to the on-disk store).
    saver: CredentialSaver,
}

/// Loads stored credentials; `None` means "not present / unusable".
type CredentialLoader = Box<dyn Fn() -> Option<Credentials>>;
/// Persists (rotated) credentials after a refresh.
type CredentialSaver = Box<dyn Fn(&Credentials)>;
/// Reads the API key; `None` means "no key set".
type KeyLoader = Box<dyn Fn() -> Option<String>>;

impl AnthropicProvider<crate::backend::UreqBackend> {
    /// Build the standard provider from the environment. Two auth modes
    /// (M11c): `ANTHROPIC_API_KEY` if set (checked per request, no refresh),
    /// otherwise the on-disk OAuth store — so the provider always constructs
    /// and only reports `auth` errors per request.
    pub fn from_env() -> Self {
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        Self::new(crate::backend::UreqBackend::new(), base_url)
    }
}

impl<B: crate::backend::Backend> AnthropicProvider<B> {
    pub fn new(backend: B, base_url: impl Into<String>) -> Self {
        Self {
            backend,
            base_url: base_url.into(),
            default_model: None,
            cancel: CancelFlag::default(),
            loader: Box::new(auth::load),
            key_loader: Box::new(load_api_key),
            credentials: RefCell::new(None),
            session_credentials: RefCell::new(None),
            #[cfg(test)]
            refresh_tokens_offered: None,
            saver: Box::new(|creds| {
                if let Err(err) = auth::store(creds) {
                    eprintln!(
                        "clanky-provider-anthropic: cannot persist refreshed credentials: {err}"
                    );
                }
            }),
        }
    }

    /// Inject the API-key loader (tests); defaults to `$ANTHROPIC_API_KEY`.
    pub fn with_api_key(mut self, key_loader: KeyLoader) -> Self {
        self.key_loader = key_loader;
        self
    }

    /// Inject the credential loader/saver (tests); both default to the
    /// on-disk store under `~/.clanky/providers/anthropic/`.
    pub fn with_credentials(
        mut self,
        loader: Box<dyn Fn() -> Option<Credentials>>,
        saver: Box<dyn Fn(&Credentials)>,
    ) -> Self {
        self.loader = loader;
        self.saver = saver;
        self
    }

    /// Advertise `model` as the handshake default.
    pub fn with_default_model(mut self, model: Option<String>) -> Self {
        self.default_model = model;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url.trim_end_matches('/'))
    }

    /// Current request auth: the API key if set, else the OAuth store
    /// (refreshing past-expiry tokens in place). A failed load is cached
    /// (not re-attempted per request) until the disk store changes or a
    /// key is set — see `current_credentials`.
    fn current_auth(&self) -> Result<AuthMode, Error> {
        self.auth_after(None)
    }

    /// Resolve request auth, treating `rejected` as a token the server has
    /// already refused (see [`Self::current_credentials`]).
    fn auth_after(&self, rejected: Option<&str>) -> Result<AuthMode, Error> {
        // The key wins: an explicitly set env var is the user's choice.
        if let Some(key) = (self.key_loader)() {
            // The key's arrival resets any cached "no usable credentials"
            // failure: when the key is later unset, the next OAuth-path
            // request reloads from scratch instead of repeating the old one.
            *self.credentials.borrow_mut() = None;
            return Ok(AuthMode::ApiKey(key));
        }
        self.current_credentials(rejected).map(AuthMode::Bearer)
    }

    /// Current OAuth credentials: the in-process ones while still live, else
    /// a (re)load from disk — refreshing past-expiry tokens in place. A
    /// failed load is cached until the disk store changes (a `login`
    /// while Clanky runs) or a key is set — see `current_auth`.
    ///
    /// `rejected` is an access token the API has just refused with 401.
    /// The server is the authority on validity (a token can be revoked, or
    /// expire server-side before our local `expires_at` says so), so a
    /// rejected token is never handed back — even if the clock says it is
    /// live. It is dropped and resolution continues, which is what makes a
    /// `login` run while Clanky is up take effect, and what lets a revoked
    /// token be replaced by a refresh.
    fn current_credentials(&self, rejected: Option<&str>) -> Result<Credentials, Error> {
        let is_rejected = |creds: &Credentials| rejected.is_some_and(|t| t == creds.access_token);
        // In-process credentials first: they may be fresher than the disk
        // (a token refreshed in this process, persisted best-effort). An
        // access token lives ~8 h, so a long session outlives the token it
        // started with: an expired or rejected entry is dropped here, not
        // returned, and resolution falls through to the disk (which
        // refreshes).
        let cached = self.session_credentials.borrow_mut().take();
        if let Some(creds) = cached
            && !creds.expired()
            && !is_rejected(&creds)
        {
            *self.session_credentials.borrow_mut() = Some(creds.clone());
            return Ok(creds);
        }
        // A cached failure means "the load ran and found no usable
        // credentials" — the per-request cost (one token-endpoint POST) is
        // already paid, so it is not repeated per request. But the failure
        // goes stale when the disk store changes: `login` succeeding while
        // Clanky runs is a documented workflow. A cheap disk read (no
        // network) checks for that: fresh on-disk credentials replace the
        // cached failure; an unchanged store repeats the cached error
        // without paying for another refresh attempt.
        let cached_err = self
            .credentials
            .borrow()
            .as_ref()
            .and_then(|c| c.as_ref().err().map(reissue_error));
        if let Some(err) = cached_err {
            if let Some(creds) = (self.loader)()
                && !creds.expired()
                && !is_rejected(&creds)
            {
                self.remember(creds.clone());
                return Ok(creds);
            }
            return Err(err);
        }
        // Otherwise (re)load: `login` may have written credentials after
        // this process started, the cached token has since expired, or the
        // server rejected it.
        match self.load_and_refresh(rejected) {
            Ok(creds) => {
                self.remember(creds.clone());
                Ok(creds)
            }
            Err(err) => {
                *self.credentials.borrow_mut() = Some(Err(reissue_error(&err)));
                Err(err)
            }
        }
    }

    /// Make `creds` the in-process credentials, clearing any cached load
    /// failure (they are now usable, so the failure is stale).
    fn remember(&self, creds: Credentials) {
        *self.credentials.borrow_mut() = None;
        *self.session_credentials.borrow_mut() = Some(creds);
    }

    /// Run one backend request, recovering once if the API rejects the
    /// OAuth token with 401. Auth is resolved per attempt; a rejected token
    /// is reported back to resolution (see [`Self::current_credentials`])
    /// so a re-`login`'d or refreshed token replaces it, and the request is
    /// retried exactly once. The API-key path never retries: a bad key is
    /// not something a re-resolution can fix (invariant: the user's key is
    /// authoritative; surface the server's error).
    ///
    /// Retrying once is safe and cheap here: a 401 means the request was
    /// rejected before any generation, so nothing was billed or streamed.
    fn with_auth<T>(
        &self,
        context: &str,
        call: impl FnMut(&AuthMode) -> Result<T, crate::backend::BackendError>,
    ) -> Result<T, Error> {
        let auth = self.current_auth()?;
        self.with_auth_mode(&auth, context, call)
    }

    /// [`Self::with_auth`] over an already-resolved auth mode. Callers that
    /// build a request body from the auth (the chat paths derive the Claude
    /// Code identity from it) resolve once and pass the result here, so the
    /// body and the wire request can never come from different credentials.
    ///
    /// A retry is only taken on the bearer path: the body was built for the
    /// bearer identity, so switching to a key that appeared mid-session
    /// (or retrying a rejected key) would put the wrong identity on the
    /// wire. In that case the original 401 is reported instead.
    fn with_auth_mode<T>(
        &self,
        auth: &AuthMode,
        context: &str,
        mut call: impl FnMut(&AuthMode) -> Result<T, crate::backend::BackendError>,
    ) -> Result<T, Error> {
        match call(auth) {
            Err(err) if err.status == Some(401) => {
                let Some(rejected) = auth.bearer_token() else {
                    // A rejected API key: report it, do not re-resolve.
                    return Err(map_backend_error(err, context));
                };
                let retry = self.auth_after(Some(rejected))?;
                if retry.bearer_token().is_none() {
                    // A key appeared mid-session; the body carries the bearer
                    // identity, so it cannot be sent on the key path.
                    return Err(map_backend_error(err, context));
                }
                call(&retry).map_err(|e| map_backend_error(e, context))
            }
            other => other.map_err(|e| map_backend_error(e, context)),
        }
    }

    /// Load credentials via the injected loader; if they exist but are
    /// expired (or are the token the server just `rejected`), refresh them
    /// first (persisting the rotated refresh token).
    fn load_and_refresh(&self, rejected: Option<&str>) -> Result<Credentials, Error> {
        let loaded = (self.loader)().ok_or_else(no_credentials_error)?;
        let rejected = rejected.is_some_and(|t| t == loaded.access_token);
        if !loaded.expired() && !rejected {
            return Ok(loaded);
        }
        self.refresh(&loaded)
    }

    /// Refresh via the token endpoint and persist the rotated credentials.
    fn refresh(&self, stale: &Credentials) -> Result<Credentials, Error> {
        #[cfg(test)]
        self.record_refresh(&stale.refresh_token);
        let response = oauth::refresh(&stale.refresh_token).map_err(map_oauth_error)?;
        let creds = Credentials {
            access_token: response.access_token,
            refresh_token: response.refresh_token,
            expires_at: auth::expiry_from(response.expires_in),
            refresh_token_expires_at: response
                .refresh_token_expires_in
                .map(|s| auth::now_ms() + s * 1000),
        };
        // Non-fatal persistence: the turn proceeds with the in-memory
        // token; the next process pays for one extra refresh.
        (self.saver)(&creds);
        Ok(creds)
    }

    /// Test-only hook: record the refresh token about to be offered to the
    /// token endpoint (used by `provider::tests` to pin what rotates).
    #[cfg(test)]
    fn record_refresh(&self, refresh_token: &str) {
        if let Some(offered) = self.refresh_tokens_offered.as_ref() {
            offered.borrow_mut().push(refresh_token.to_string());
        }
    }
}

/// `clanky_protocol::Error` is not `Clone`; reissue a provider error.
fn reissue_error(err: &Error) -> Error {
    match err {
        Error::Provider {
            code,
            message,
            retryable,
            retry_after_ms,
        } => Error::Provider {
            code: *code,
            message: message.clone(),
            retryable: *retryable,
            retry_after_ms: *retry_after_ms,
        },
        other => Error::Provider {
            code: ErrorCode::Internal,
            message: other.to_string(),
            retryable: false,
            retry_after_ms: None,
        },
    }
}

/// The refresh token has expired or been rotated away: re-login (the key
/// alternative is noted in `no_credentials_error`, not here — a re-login is
/// the one-step fix for someone on the OAuth path).
fn login_expired_error() -> Error {
    Error::Provider {
        code: ErrorCode::Auth,
        message: "login expired — run `clanky-provider-anthropic login`".into(),
        retryable: false,
        retry_after_ms: None,
    }
}

/// No usable credentials at all: both ways to get them, one actionable step
/// each.
fn no_credentials_error() -> Error {
    Error::Provider {
        code: ErrorCode::Auth,
        message: "not logged in — run `clanky-provider-anthropic login`, or set ANTHROPIC_API_KEY"
            .into(),
        retryable: false,
        retry_after_ms: None,
    }
}

/// The API key from the environment, if set to a non-empty value.
fn load_api_key() -> Option<String> {
    std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
}

/// Map an OAuth-flow failure to a protocol error. Only the documented
/// "refresh token expired/rotated" error code (`invalid_grant`) means
/// re-login — matching on the substring "invalid" would send any other
/// 400/401 (e.g. `invalid_client`, a disabled app) to a login that cannot
/// fix it; those surface verbatim with the status for context.
fn map_oauth_error(err: OAuthError) -> Error {
    match err {
        OAuthError::Http { status, body } if status == 400 || status == 401 => {
            let body_text = oauth::extract_error(&body);
            if body_text.contains("invalid_grant") {
                login_expired_error()
            } else {
                Error::Provider {
                    code: ErrorCode::Auth,
                    message: format!("token refresh failed: {status}: {body_text}"),
                    retryable: false,
                    retry_after_ms: None,
                }
            }
        }
        OAuthError::Http { status, body } => Error::Provider {
            code: ErrorCode::Backend,
            message: format!(
                "token refresh failed: {status}: {}",
                oauth::extract_error(&body)
            ),
            retryable: true,
            retry_after_ms: None,
        },
        OAuthError::Network(message) => Error::Provider {
            code: ErrorCode::Backend,
            message: format!("token refresh failed: {message}"),
            retryable: true,
            retry_after_ms: None,
        },
        OAuthError::Malformed(message) => Error::Provider {
            code: ErrorCode::Protocol,
            message,
            retryable: false,
            retry_after_ms: None,
        },
    }
}

impl<B: crate::backend::Backend> Handler for AnthropicProvider<B> {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            name: PROVIDER_NAME.into(),
            capabilities: Capabilities {
                list_models: true,
                thinking: true,
                tools: true,
            },
            default_model: self.default_model.clone(),
        }
    }

    fn set_cancel_flag(&mut self, flag: CancelFlag) {
        self.cancel = flag;
    }

    fn list_models(&mut self) -> Result<Vec<ModelInfo>, Error> {
        let body = self.with_auth("listing models", |auth| {
            self.backend.get_model_list(&self.url("v1/models"), auth)
        })?;
        parse_model_list(&body)
    }

    fn chat(
        &mut self,
        request: &ChatRequest,
        sink: &mut dyn FnMut(ChunkPayload),
    ) -> Result<ChatDone, Error> {
        let auth = self.current_auth()?;
        let streaming = wants_stream(request.sampling.as_ref());
        let body = adapter::build_request_body(
            &request.model,
            &request.messages,
            request.tools.as_deref(),
            request.sampling.as_ref(),
            request.thinking,
            streaming,
            adapter::Identity::from(&auth),
        )?;
        // The same `stream` decision that went into the body picks the
        // transport: a `stream = false` response is one JSON object, not
        // SSE — feeding it through the stream parser would corrupt or
        // discard the user's explicitly requested shape.
        if !streaming {
            return self.chat_non_streaming(&auth, &body, sink);
        }
        let payloads = self.with_auth_mode(&auth, "chat completion", |auth| {
            self.backend
                .post_stream(&self.url("v1/messages"), auth, &body)
        })?;
        let mut state = adapter::StreamState::default();
        let mut stopped = false;
        for payload in payloads {
            // Spec §7: stop promptly once the client cancels. The check runs
            // between SSE events; a cancel during a blocked read is handled
            // by the client's kill fallback.
            if self.cancel.is_cancelled() {
                return Ok(ChatDone {
                    finish_reason: FinishReason::Cancelled,
                    usage: state.clone_usage(),
                });
            }
            let payload = payload.map_err(|e| map_backend_error(e, "chat stream"))?;
            let trimmed = payload.trim();
            if trimmed.is_empty() {
                continue;
            }
            let event: adapter::StreamEvent = serde_json::from_str(trimmed)
                .map_err(|e| Error::Protocol(format!("malformed stream event: {e}")))?;
            match state.ingest(&event, sink) {
                adapter::StreamOutcome::Continue => {}
                adapter::StreamOutcome::Stopped => {
                    stopped = true;
                    break;
                }
                adapter::StreamOutcome::Error(error) => {
                    // A 200 is not a success: Anthropic reports mid-stream
                    // failures (overloaded, etc.) as an `error` event. The
                    // chunks already delivered stay in the client's partial
                    // round; the turn fails with the provider's message.
                    return Err(provider_error_from_body(&error));
                }
            }
        }
        if !stopped {
            // A stream that stops without `message_stop` was cut off
            // mid-answer; reporting `stop` would turn a truncated response
            // into a successful turn. What streamed before the cut stays.
            return Err(Error::Provider {
                code: ErrorCode::Backend,
                message: "stream ended before message_stop (the answer was cut off)".into(),
                retryable: true,
                retry_after_ms: None,
            });
        }
        let parts = state.finish();
        Ok(ChatDone {
            finish_reason: parts.finish_reason,
            usage: parts.usage,
        })
    }
}

impl<B: crate::backend::Backend> AnthropicProvider<B> {
    /// The non-streaming path (`stream = false` in `sampling`): POST and
    /// read the whole response, then translate it via
    /// [`adapter::response_to_events`], which emits the same chunks the
    /// streaming path would have — the protocol stays streaming-first
    /// regardless of what the backend wire request asked for.
    ///
    /// Cancellation granularity here is whole-response (no event
    /// boundaries to check between); that is the shape the user asked for.
    fn chat_non_streaming(
        &self,
        auth: &AuthMode,
        body: &str,
        sink: &mut dyn FnMut(ChunkPayload),
    ) -> Result<ChatDone, Error> {
        let response = self.with_auth_mode(auth, "chat completion", |auth| {
            self.backend
                .post_message(&self.url("v1/messages"), auth, body)
        })?;
        let trimmed = response.trim();
        if trimmed.is_empty() {
            return Err(Error::Protocol(
                "empty response body from a non-streaming request".into(),
            ));
        }
        let parsed: adapter::AnthropicResponse = serde_json::from_str(trimmed)
            .map_err(|e| Error::Protocol(format!("malformed messages response: {e}")))?;
        if let Some(err) = parsed.error.as_ref() {
            // The non-streaming error shape rides in the 200/body the
            // adapter parses (`{"type":"error","error":{...}}`).
            return Err(provider_error_from_body(err));
        }
        let parts = adapter::response_to_events(&parsed, sink);
        Ok(ChatDone {
            finish_reason: parts.finish_reason,
            usage: parts.usage,
        })
    }
}

fn parse_model_list(body: &str) -> Result<Vec<ModelInfo>, Error> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| Error::Protocol(format!("malformed models response: {e}")))?;
    let data = root
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| Error::Protocol("models response has no `data` array".into()))?;
    Ok(data
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_string();
            let caps = item.get("capabilities");
            let context_window = item.get("max_input_tokens").and_then(|v| v.as_u64());
            let pricing = MODEL_PRICING
                .iter()
                .find(|(needle, _, _)| id.contains(needle));
            let supports_thinking = caps
                .and_then(|c| c.get("thinking"))
                .and_then(|t| t.get("supported"))
                .and_then(|v| v.as_bool());
            Some(ModelInfo {
                id,
                display_name: item
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                context_window,
                supports_thinking,
                // Every Messages API model supports tool use.
                supports_tools: Some(true),
                supports_text_generation: Some(true),
                input_price_per_mtok: pricing.map(|(_, i, _)| *i),
                output_price_per_mtok: pricing.map(|(_, _, o)| *o),
                cache_read_price_per_mtok: None,
            })
        })
        .collect())
}

/// Map an Anthropic error object (a stream `error` event or a 200 body's
/// `error` field) to a request-scoped protocol error. The `type` picks the
/// protocol code — `overloaded_error`/`api_error` are retryable backend
/// failures, `rate_limit_error` a retryable rate limit, and the client-side
/// error types are not retried. The provider's own `message` is surfaced
/// verbatim (falling back to the error type only when it is absent).
fn provider_error_from_body(err: &adapter::AnthropicErrorBody) -> Error {
    let kind = err.r#type.as_deref().unwrap_or("");
    let code = match kind {
        "authentication_error" | "permission_error" => ErrorCode::Auth,
        "rate_limit_error" => ErrorCode::RateLimit,
        "invalid_request_error" | "not_found_error" | "request_too_large" => {
            ErrorCode::InvalidRequest
        }
        _ => ErrorCode::Backend,
    };
    let message = err
        .message
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            if kind.is_empty() {
                "unknown provider error".into()
            } else {
                format!("provider error: {kind}")
            }
        });
    Error::Provider {
        code,
        message,
        retryable: matches!(code, ErrorCode::RateLimit | ErrorCode::Backend),
        retry_after_ms: None,
    }
}

/// Map a backend (HTTP-layer) failure to a request-scoped protocol error.
fn map_backend_error(err: crate::backend::BackendError, context: &str) -> Error {
    let crate::backend::BackendError {
        status,
        message,
        retry_after_ms,
    } = err;
    let code = match status {
        Some(401 | 403) => ErrorCode::Auth,
        Some(429) => ErrorCode::RateLimit,
        Some(400 | 404 | 422) => ErrorCode::InvalidRequest,
        _ => ErrorCode::Backend,
    };
    let status_note = status.map_or_else(String::new, |s| format!("{s}: "));
    let detail = if message.trim().is_empty() {
        format!("request failed ({context})")
    } else {
        crate::backend::truncate_body(&adapter::extract_error_message(message.trim()), 400)
    };
    Error::Provider {
        code,
        message: format!("{status_note}{detail}"),
        retryable: matches!(code, ErrorCode::RateLimit | ErrorCode::Backend),
        // Spec §8: `retryAfterMs` rides on `rateLimit` and `backend`
        // errors — a 503/529 that carries a `Retry-After` is telling the
        // client exactly when to come back.
        retry_after_ms: if matches!(code, ErrorCode::RateLimit | ErrorCode::Backend) {
            retry_after_ms
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{StreamEvent, StreamState};
    use clanky_protocol::{ChatMessage, ChunkPayload, Tool, Usage};
    use serde_json::json;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Run `f` when the guard is dropped (test cleanup).
    fn defer<F: FnMut()>(f: F) -> impl Drop {
        struct Guard<F: FnMut()>(F);
        impl<F: FnMut()> Drop for Guard<F> {
            fn drop(&mut self) {
                (self.0)();
            }
        }
        Guard(f)
    }

    /// The spike's streaming captures, pinned in `tests/fixtures/`
    /// (one per shape: plain text, thinking, tool_use).
    const STREAM_BASIC: &str = include_str!("../tests/fixtures/stream-basic.txt");
    const STREAM_TOOLS: &str = include_str!("../tests/fixtures/stream-tools.txt");
    const STREAM_THINKING: &str = include_str!("../tests/fixtures/stream-thinking.txt");

    /// A canned backend that never touches disk (credentials injected).
    fn test_creds() -> Credentials {
        Credentials {
            access_token: "sk-ant-oat01-test".into(),
            refresh_token: "sk-ant-ort01-test".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        }
    }

    /// Records requests and replays a captured SSE stream.
    #[derive(Default)]
    struct MockBackend {
        posts: RefCell<Vec<(String, String)>>,
        /// API keys seen by `post_stream` (empty on the bearer path).
        api_keys: RefCell<Vec<String>>,
        /// Bearer access tokens seen by `post_stream`, in order (the
        /// token-rotation tests pin which token each attempt carried).
        bearer_tokens: RefCell<Vec<String>>,
        /// Bearer access tokens the mock API answers with 401 — the
        /// server-side "this token is dead" signal that a local
        /// `expires_at` check cannot predict (revocation, early expiry).
        reject_tokens: RefCell<Vec<String>>,
        /// Bodies recorded by `post_message` (the non-streaming path).
        non_stream_posts: RefCell<Vec<(String, String)>>,
        /// The canned non-streaming body `post_message` returns.
        response: RefCell<Option<Result<String, crate::backend::BackendError>>>,
        sse: Vec<String>,
        post_error: Option<crate::backend::BackendError>,
    }

    impl MockBackend {
        /// The 401 the API returns for an access token it no longer honors.
        fn unauthorized() -> crate::backend::BackendError {
            crate::backend::BackendError::new(
                Some(401),
                r#"{"type":"error","error":{"type":"authentication_error","message":"OAuth access token has expired. Re-authenticate to continue."}}"#,
            )
        }

        /// Record the bearer token and return the 401 if the mock is set to
        /// reject it.
        fn check_token(&self, auth: &AuthMode) -> Result<(), crate::backend::BackendError> {
            let AuthMode::Bearer(c) = auth else {
                return Ok(());
            };
            self.bearer_tokens.borrow_mut().push(c.access_token.clone());
            if self.reject_tokens.borrow().contains(&c.access_token) {
                return Err(Self::unauthorized());
            }
            Ok(())
        }
    }

    impl crate::backend::Backend for MockBackend {
        fn get_model_list(
            &self,
            _url: &str,
            auth: &AuthMode,
        ) -> Result<String, crate::backend::BackendError> {
            self.check_token(auth)?;
            Ok(r#"{"data": []}"#.into())
        }

        fn post_message(
            &self,
            url: &str,
            auth: &AuthMode,
            body: &str,
        ) -> Result<String, crate::backend::BackendError> {
            self.non_stream_posts
                .borrow_mut()
                .push((url.to_string(), body.to_string()));
            if let AuthMode::ApiKey(k) = auth {
                assert_eq!(k, "sk-ant-api03-test", "unexpected auth: {auth:?}")
            }
            self.check_token(auth)?;
            self.response
                .borrow_mut()
                .take()
                .expect("a non-streaming chat ran without a canned response")
        }

        fn post_stream(
            &self,
            url: &str,
            auth: &AuthMode,
            body: &str,
        ) -> Result<
            Box<dyn Iterator<Item = Result<String, crate::backend::BackendError>>>,
            crate::backend::BackendError,
        > {
            if let AuthMode::ApiKey(key) = auth {
                assert_eq!(key, "sk-ant-api03-test", "unexpected auth: {auth:?}");
                self.api_keys.borrow_mut().push(key.clone());
            }
            self.posts
                .borrow_mut()
                .push((url.to_string(), body.to_string()));
            self.check_token(auth)?;
            if let Some(err) = &self.post_error {
                return Err(err.clone());
            }
            Ok(Box::new(self.sse.clone().into_iter().map(Ok)))
        }
    }

    /// The captured SSE text → the payload strings the backend yields
    /// (`data:` lines only, one per event — what `backend::sse_payloads`
    /// produces off the wire, with the `event:` lines ignored).
    fn payloads(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line).to_string())
            .filter(|line| !line.trim().is_empty())
            .collect()
    }

    fn provider(sse: Vec<String>) -> AnthropicProvider<MockBackend> {
        AnthropicProvider::new(
            MockBackend {
                sse,
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_credentials(Box::new(|| Some(test_creds())), Box::new(|_| {}))
    }

    /// A provider whose backend serves one canned whole-body response (the
    /// non-streaming path) and no stream.
    fn non_streaming_provider(
        response: Result<String, crate::backend::BackendError>,
    ) -> AnthropicProvider<MockBackend> {
        AnthropicProvider::new(
            MockBackend {
                response: RefCell::new(Some(response)),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_credentials(Box::new(|| Some(test_creds())), Box::new(|_| {}))
    }

    /// A chat request asking `stream: false` in `sampling` (the user's
    /// explicit choice, honored end to end).
    fn non_streaming_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
        let mut req = request(model, messages);
        req.sampling = Some(clanky_protocol::Sampling::from_iter([(
            "stream".into(),
            serde_json::json!(false),
        )]));
        req
    }

    fn run_chat(
        provider: &mut AnthropicProvider<MockBackend>,
        request: &ChatRequest,
    ) -> (Vec<ChunkPayload>, Result<ChatDone, Error>) {
        let mut chunks = Vec::new();
        let done = provider.chat(request, &mut |c| chunks.push(c));
        (chunks, done)
    }

    fn request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages,
            tools: None,
            sampling: None,
            thinking: None,
        }
    }

    // --- streaming chat ---------------------------------------------------

    #[test]
    fn plain_stream_answers_with_text_and_usage() {
        let mut provider = provider(payloads(STREAM_BASIC));
        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("list 5 numbers")],
            ),
        );

        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "1,2,3,4,5");

        let done = done.unwrap();
        assert_eq!(done.finish_reason, FinishReason::Stop);
        assert_eq!(
            done.usage,
            Some(Usage {
                prompt_tokens: Some(685),
                completion_tokens: Some(13),
                cached_tokens: Some(0),
            })
        );
    }

    #[test]
    fn tool_stream_maps_to_tool_call_chunks_and_runs_the_loop_shape() {
        let mut provider = provider(payloads(STREAM_TOOLS));
        let mut req = request(
            "claude-haiku-4-5-20251001",
            vec![ChatMessage::user("list /tmp with the bash tool")],
        );
        req.tools = Some(vec![Tool {
            name: "bash".into(),
            description: Some("Run a shell command".into()),
            parameters: None,
        }]);
        let (chunks, done) = run_chat(&mut provider, &req);

        let starts: Vec<&ChunkPayload> = chunks
            .iter()
            .filter(|c| matches!(c, ChunkPayload::ToolCallStart { .. }))
            .collect();
        assert_eq!(starts.len(), 1);
        match starts[0] {
            ChunkPayload::ToolCallStart { index, id, name } => {
                assert_eq!(*index, 0);
                assert_eq!(id, "toolu_01Ko64L89gKDZTEabFP8ZXrQ");
                assert_eq!(name, "bash");
            }
            _ => unreachable!(),
        }
        let args: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::ToolCallArgs { args_chunk, .. } => Some(args_chunk.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args).unwrap(),
            json!({"command": "ls -la /tmp"})
        );
        // The turn ends ToolCalls, so the agentic loop runs the tool.
        assert_eq!(done.unwrap().finish_reason, FinishReason::ToolCalls);

        // The request that went out asked for a stream.
        let body: serde_json::Value =
            serde_json::from_str(&provider.backend.posts.borrow()[0].1).unwrap();
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn thinking_stream_surfaces_thinking_chunks() {
        let mut provider = provider(payloads(STREAM_THINKING));
        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("17*23?")],
            ),
        );

        let thinking: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Thinking { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(thinking.contains("17 * 23"), "{thinking}");
        // The visible answer is clean.
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "17 × 23 = 391");
        assert_eq!(done.unwrap().finish_reason, FinishReason::Stop);
    }

    #[test]
    fn a_pause_turn_stream_surfaces_as_continuable() {
        // Anthropic interrupted the turn server-side (`pause_turn`): the
        // streamed text is real and stays, and the done reason is the
        // protocol's Continuable — not a plain stop, which would silently
        // truncate a long turn.
        let mut provider = provider(payloads(include_str!(
            "../tests/fixtures/stream-pause-turn.txt"
        )));
        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("list 5 numbers")],
            ),
        );
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "1,2,3,4,5");
        let done = done.unwrap();
        assert_eq!(done.finish_reason, FinishReason::Continuable);
        // The partial round's usage is still reported (core decides what
        // to bill for an unfinished turn).
        assert_eq!(done.usage.as_ref().unwrap().completion_tokens, Some(13));
    }

    #[test]
    fn a_stream_error_after_text_fails_the_turn_and_keeps_the_partial_text() {
        // Anthropic reports mid-stream failures as an `error` event after
        // the HTTP 200 and any text already streamed. That must surface as
        // a provider error with the provider's own message — never as a
        // successful `stop` — while the text that arrived before it stays.
        let sse = vec![
            json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}
            })
            .to_string(),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text"}
            })
            .to_string(),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "partial"}
            })
            .to_string(),
            json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "Overloaded"}
            })
            .to_string(),
        ];
        let mut provider = provider(sse);
        let (chunks, done) = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        );
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "partial", "the streamed text before the error stays");
        match done {
            Err(Error::Provider {
                code,
                message,
                retryable,
                ..
            }) => {
                assert_eq!(code, ErrorCode::Backend);
                assert!(retryable, "overloaded is transient");
                assert!(message.contains("Overloaded"), "{message}");
            }
            other => panic!("expected a provider error, got {other:?}"),
        }
    }

    #[test]
    fn a_stream_that_ends_without_message_stop_is_a_cut_off_failure() {
        // EOF before `message_stop` is a truncated answer: reporting `stop`
        // would mark it successful. The partial text still streamed.
        let sse = vec![
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text"}
            })
            .to_string(),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "cut off"}
            })
            .to_string(),
        ];
        let mut provider = provider(sse);
        let (chunks, done) = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        );
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "cut off");
        match done {
            Err(Error::Provider {
                code,
                message,
                retryable,
                ..
            }) => {
                assert_eq!(code, ErrorCode::Backend);
                assert!(retryable);
                assert!(message.contains("message_stop"), "{message}");
            }
            other => panic!("expected a provider error, got {other:?}"),
        }
    }

    #[test]
    fn stream_error_types_map_to_protocol_codes() {
        // The provider's error type picks the protocol code: rate limits
        // stay rate limits (and retryable), auth failures are not retried.
        let cases = [
            ("rate_limit_error", ErrorCode::RateLimit, true),
            ("authentication_error", ErrorCode::Auth, false),
            ("invalid_request_error", ErrorCode::InvalidRequest, false),
        ];
        for (kind, expected_code, expected_retryable) in cases {
            let sse = vec![
                json!({
                    "type": "error",
                    "error": {"type": kind, "message": "provider says no"}
                })
                .to_string(),
            ];
            let mut provider = provider(sse);
            let err = run_chat(
                &mut provider,
                &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
            )
            .1
            .unwrap_err();
            match err {
                Error::Provider {
                    code,
                    message,
                    retryable,
                    ..
                } => {
                    assert_eq!(code, expected_code, "type {kind}");
                    assert_eq!(retryable, expected_retryable, "type {kind}");
                    assert!(message.contains("provider says no"), "{message}");
                }
                other => panic!("expected a provider error, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_pause_turn_body_on_the_non_streaming_path_is_continuable() {
        let mut provider = non_streaming_provider(Ok(include_str!(
            "../tests/fixtures/resp-pause-turn.json"
        )
        .into()));
        let (chunks, done) = run_chat(
            &mut provider,
            &non_streaming_request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        );
        assert_eq!(done.unwrap().finish_reason, FinishReason::Continuable);
        assert!(!chunks.is_empty(), "the partial text is kept");
    }

    #[test]
    fn a_user_sampling_stream_false_wins_over_the_provider_default() {
        // Invariant: the user's `stream = false` in sampling is authoritative
        // — the provider never flips it back on, and the wire body carries
        // the user's value, not the streaming default.
        let mut provider =
            non_streaming_provider(Ok(include_str!("../tests/fixtures/resp-basic.json").into()));
        let mut req = request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]);
        req.sampling = Some(clanky_protocol::Sampling::from_iter([(
            "stream".into(),
            json!(false),
        )]));
        let _ = run_chat(&mut provider, &req).1;
        let body: serde_json::Value =
            serde_json::from_str(&provider.backend.non_stream_posts.borrow()[0].1).unwrap();
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn chat_posts_to_the_messages_endpoint_with_bearer_credentials() {
        let mut provider = provider(Vec::new());
        let _ = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1;
        assert_eq!(
            provider.backend.posts.borrow()[0].0,
            "https://api.anthropic.com/v1/messages"
        );
    }

    // --- non-streaming chat (`stream = false` in sampling) ----------------

    #[test]
    fn a_user_sampling_stream_false_takes_the_non_streaming_path() {
        // Invariant: the user's `stream = false` is accepted *and* used —
        // the response is one JSON body, never fed through the SSE parser.
        let mut provider =
            non_streaming_provider(Ok(include_str!("../tests/fixtures/resp-basic.json").into()));
        let (chunks, done) = run_chat(
            &mut provider,
            &non_streaming_request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        );
        let done = done.unwrap();
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hi! 👋");
        assert_eq!(done.finish_reason, FinishReason::Stop);
        let usage = done.usage.expect("usage from the response body");
        assert_eq!(usage.prompt_tokens, Some(675));
        assert_eq!(usage.completion_tokens, Some(8));

        // The request went out asking for exactly what the user set…
        let body: serde_json::Value =
            serde_json::from_str(&provider.backend.non_stream_posts.borrow()[0].1).unwrap();
        assert_eq!(body["stream"], false);
        // …over the one-shot transport, with no streaming call at all.
        assert!(
            provider.backend.posts.borrow().is_empty(),
            "a stream=false request must not hit the SSE transport"
        );
    }

    #[test]
    fn a_non_streaming_tool_call_matches_the_streamed_shape() {
        // The whole-body path emits the same chunks the SSE path does —
        // the client cannot tell which transport served the turn.
        let mut provider =
            non_streaming_provider(Ok(include_str!("../tests/fixtures/resp-tools.json").into()));
        let mut req = non_streaming_request(
            "claude-haiku-4-5-20251001",
            vec![ChatMessage::user("list /tmp with the bash tool")],
        );
        req.tools = Some(vec![Tool {
            name: "bash".into(),
            description: Some("Run a shell command".into()),
            parameters: None,
        }]);
        let (chunks, done) = run_chat(&mut provider, &req);

        let starts: Vec<&ChunkPayload> = chunks
            .iter()
            .filter(|c| matches!(c, ChunkPayload::ToolCallStart { .. }))
            .collect();
        assert_eq!(starts.len(), 1);
        match starts[0] {
            ChunkPayload::ToolCallStart { index, id, name } => {
                assert_eq!(*index, 0);
                assert_eq!(id, "toolu_01BhVetyfKsqmX56rNskCQuh");
                assert_eq!(name, "bash");
            }
            _ => unreachable!(),
        }
        let args: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::ToolCallArgs { args_chunk, .. } => Some(args_chunk.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args).unwrap(),
            json!({"command": "ls -1 /tmp | wc -l"})
        );
        assert_eq!(done.unwrap().finish_reason, FinishReason::ToolCalls);
    }

    #[test]
    fn a_non_streaming_thinking_response_surfaces_thinking_chunks() {
        let mut provider = non_streaming_provider(Ok(include_str!(
            "../tests/fixtures/resp-thinking.json"
        )
        .into()));
        let (chunks, done) = run_chat(
            &mut provider,
            &non_streaming_request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("17*23?")],
            ),
        );
        let thinking: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Thinking { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(thinking.contains("17 * 23"), "{thinking}");
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "17 × 23 = **391**");
        assert_eq!(done.unwrap().finish_reason, FinishReason::Stop);
    }

    #[test]
    fn a_malformed_non_streaming_body_is_a_protocol_error_not_sse_garbage() {
        // Before this fix, stream=false bodies went through the SSE parser
        // and surfaced as a confusing "malformed stream event" (or worse,
        // silent garbage). The one-shot path names the actual failure.
        let mut provider = non_streaming_provider(Ok("<html>gateway</html>".into()));
        let err = run_chat(
            &mut provider,
            &non_streaming_request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Protocol(message) => {
                assert!(message.contains("malformed messages response"), "{message}")
            }
            other => panic!("unexpected: {other}"),
        }
    }

    #[test]
    fn an_error_body_on_the_non_streaming_path_surfaces_as_a_provider_error() {
        let body = r#"{"type":"error","error":{"type":"api_error","message":"boom"}}"#;
        let mut provider = non_streaming_provider(Ok(body.into()));
        let err = run_chat(
            &mut provider,
            &non_streaming_request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Provider { code, message, .. } => {
                assert_eq!(code, ErrorCode::Backend);
                assert_eq!(message, "boom");
            }
            other => panic!("unexpected: {other}"),
        }
    }

    #[test]
    fn an_http_error_on_the_non_streaming_path_maps_like_the_streaming_one() {
        let mut provider = non_streaming_provider(Err(crate::backend::BackendError::new(
            Some(429),
            "rate limited",
        )));
        let err = run_chat(
            &mut provider,
            &non_streaming_request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Provider {
                code, retryable, ..
            } => {
                assert_eq!(code, ErrorCode::RateLimit);
                assert!(retryable);
            }
            other => panic!("unexpected: {other}"),
        }
    }

    // --- cancellation -----------------------------------------------------

    #[test]
    fn cancel_between_events_stops_generation_and_reports_cancelled() {
        // The basic capture, cut short after the first text delta (what the
        // stream looks like when the user hits ctrl+c between events).
        let events = payloads(STREAM_BASIC);
        let mut provider = provider(events[..4].to_vec());
        provider.cancel.cancel();
        let (chunks, done) = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        );
        let done = done.unwrap();
        assert_eq!(
            done.finish_reason,
            FinishReason::Cancelled,
            "the client's cancel, not the stream's own stop"
        );
        // Whatever was emitted before the cancel stays.
        assert!(chunks.is_empty(), "nothing was streamed yet");
    }

    // --- API-key mode (M11c) ---------------------------------------------

    /// The M11c done-condition: an API-key user gets identical behavior
    /// through the same adapter — same endpoint, same request body, only
    /// the auth differs.
    #[test]
    fn an_api_key_user_gets_identical_behavior_through_the_same_adapter() {
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| Some("sk-ant-api03-test".into())))
        .with_credentials(Box::new(|| None), Box::new(|_| {}));

        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("list 5 numbers")],
            ),
        );
        // Identical answer shape to the bearer-path fixture test.
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "1,2,3,4,5");
        assert_eq!(done.unwrap().finish_reason, FinishReason::Stop);
        assert_eq!(
            provider.backend.api_keys.borrow().as_slice(),
            ["sk-ant-api03-test"],
            "the key path authenticates every request"
        );
        // Same endpoint and body as the bearer test pins.
        assert_eq!(
            provider.backend.posts.borrow()[0].0,
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn an_explicit_api_key_wins_over_stored_credentials() {
        // Invariant: the user's explicit env var is authoritative — it
        // selects the mode, not the program's preference.
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: Vec::new(),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| Some("sk-ant-api03-test".into())))
        .with_credentials(Box::new(|| Some(test_creds())), Box::new(|_| {}));
        let _ = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1;
        assert_eq!(
            provider.backend.api_keys.borrow().as_slice(),
            ["sk-ant-api03-test"]
        );
    }

    #[test]
    fn without_a_key_or_credentials_the_error_names_both_fixes() {
        let mut provider =
            AnthropicProvider::new(MockBackend::default(), "https://api.anthropic.com")
                .with_api_key(Box::new(|| None))
                .with_credentials(Box::new(|| None), Box::new(|_| {}));
        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Provider { code, message, .. } => {
                assert_eq!(code, ErrorCode::Auth);
                assert_eq!(
                    message,
                    "not logged in — run `clanky-provider-anthropic login`, or set ANTHROPIC_API_KEY"
                );
            }
            other => panic!("unexpected: {other}"),
        }
    }

    /// The documented re-login trigger is exactly `invalid_grant` (the
    /// refresh token expired or was rotated away). Any other token-endpoint
    /// 400/401 — including `invalid_client`, which a re-login cannot fix —
    /// must surface verbatim instead of pointing at `login`.
    #[test]
    fn token_refresh_errors_map_by_oauth_error_code() {
        let err = map_oauth_error(OAuthError::Http {
            status: 400,
            body: r#"{"error":"invalid_grant","error_description":"token expired"}"#.into(),
        });
        match err {
            Error::Provider { code, message, .. } => {
                assert_eq!(code, ErrorCode::Auth);
                assert_eq!(
                    message,
                    "login expired — run `clanky-provider-anthropic login`"
                );
            }
            other => panic!("unexpected: {other}"),
        }

        // `invalid_client` (bad/revoked client credentials): not fixable by
        // re-login, and pre-fix the bare-"invalid" match sent it there.
        let err = map_oauth_error(OAuthError::Http {
            status: 401,
            body: r#"{"error":"invalid_client","error_description":"unknown client"}"#.into(),
        });
        match err {
            Error::Provider { code, message, .. } => {
                assert_eq!(code, ErrorCode::Auth);
                assert!(
                    message.contains("invalid_client") && message.contains("401"),
                    "{message}"
                );
                assert!(!message.contains("login"), "{message}");
            }
            other => panic!("unexpected: {other}"),
        }
    }

    /// The README's live-relogin workflow: after the refresh token expires
    /// (an `invalid_grant` from the token endpoint → "login expired"), a
    /// `clanky-provider-anthropic login` *while Clanky is running* writes
    /// fresh credentials to disk — the very next request must pick them up
    /// without a restart, and the expired token is not re-offered to the
    /// token endpoint.
    #[test]
    fn a_login_written_while_running_is_picked_up_on_the_next_request() {
        oauth::cache_test_hooks::arm(Err(400));
        let refreshes = |provider: &mut AnthropicProvider<MockBackend>| -> Vec<String> {
            let offered = provider
                .refresh_tokens_offered
                .as_ref()
                .expect("test set refresh_tokens_offered")
                .borrow()
                .clone();
            oauth::cache_test_hooks::disarm();
            offered
        };
        let _guard = defer(|| {
            oauth::cache_test_hooks::disarm();
        });

        // Expired credentials on disk (as after ~8h of access-token life,
        // past the refresh token's own lifetime).
        let expired = |refresh_token: &str| Credentials {
            access_token: "stale".into(),
            refresh_token: refresh_token.into(),
            expires_at: auth::now_ms() - 1_000,
            refresh_token_expires_at: None,
        };
        let live = |token: &str| Credentials {
            access_token: token.into(),
            refresh_token: "on-disk".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        };
        // The disk store starts expired; the loader reads whatever is on
        // disk at call time (like the real on-disk store).
        let disk: Rc<RefCell<Option<Credentials>>> = Rc::new(RefCell::new(Some(expired("r0"))));
        let offered: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let read_disk = Rc::clone(&disk);
        let write_disk = Rc::clone(&disk);
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| None))
        .with_credentials(
            Box::new(move || read_disk.borrow().clone()),
            Box::new(move |c| *write_disk.borrow_mut() = Some(c.clone())),
        );
        provider.refresh_tokens_offered = Some(offered.clone());

        // Turn 1: the refresh with the stale token fails — the error is
        // the actionable one, and no credentials get cached as usable.
        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match &err {
            Error::Provider { code, message, .. } => {
                assert_eq!(*code, ErrorCode::Auth);
                assert_eq!(
                    message,
                    "login expired — run `clanky-provider-anthropic login`"
                );
            }
            other => panic!("unexpected: {other}"),
        }
        assert_eq!(offered.borrow().as_slice(), ["r0"]);

        // The user runs `login` (fresh credentials land on disk).
        *disk.borrow_mut() = Some(live("sk-ant-oat01-fresh"));

        // Turn 2, same process: the fresh store is picked up; the stale
        // refresh token is not offered again and no refresh happens at all.
        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("list 5 numbers")],
            ),
        );
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "1,2,3,4,5");
        assert_eq!(done.unwrap().finish_reason, FinishReason::Stop);
        assert_eq!(
            refreshes(&mut provider),
            vec!["r0".to_string()],
            "only the first turn's stale token reached the token endpoint"
        );
    }

    // --- token lifetime in a long-running session --------------------------

    /// BUG (reported): a session that outlived its access token never
    /// refreshed. `session_credentials` was returned unconditionally, so the
    /// token loaded at process start was used forever — the ~8 h token
    /// silently expired mid-session and every later turn 401'd with "OAuth
    /// access token has expired", even though the refresh token was still
    /// good. Resolution now drops an expired in-process token and goes back
    /// to the store, which refreshes.
    #[test]
    fn an_expired_in_process_token_is_refreshed_instead_of_reused() {
        oauth::cache_test_hooks::arm(Ok(r#"{"access_token":"sk-ant-oat01-fresh",
            "refresh_token":"sk-ant-ort01-rotated","expires_in":28800}"#));
        let _guard = defer(oauth::cache_test_hooks::disarm);

        // The token loaded at process start.
        let start = Credentials {
            access_token: "sk-ant-oat01-test".into(),
            refresh_token: "sk-ant-ort01-test".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        };
        let disk: Rc<RefCell<Option<Credentials>>> = Rc::new(RefCell::new(Some(start)));
        let read_disk = Rc::clone(&disk);
        let write_disk = Rc::clone(&disk);
        let offered: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| None))
        .with_credentials(
            Box::new(move || read_disk.borrow().clone()),
            Box::new(move |c| *write_disk.borrow_mut() = Some(c.clone())),
        );
        provider.refresh_tokens_offered = Some(offered.clone());

        // Turn 1: the token is live — used as-is, no refresh.
        run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap();
        assert_eq!(
            provider.backend.bearer_tokens.borrow().as_slice(),
            ["sk-ant-oat01-test"]
        );
        assert!(offered.borrow().is_empty(), "a live token needs no refresh");

        // The access token expires while the process keeps running. (The
        // in-process copy is expired directly: the session cache is what
        // the bug pinned, and a real 8 h wait is not testable.)
        let stale = provider.session_credentials.borrow().clone().unwrap();
        *provider.session_credentials.borrow_mut() = Some(Credentials {
            expires_at: auth::now_ms() - 1_000,
            ..stale
        });
        // The store still holds the same token — also past its expiry.
        let stored = disk.borrow().clone().unwrap();
        *disk.borrow_mut() = Some(Credentials {
            expires_at: auth::now_ms() - 1_000,
            ..stored
        });
        provider.backend.bearer_tokens.borrow_mut().clear();

        // Turn 2: the expired in-process token must not be handed out
        // again — the store is re-read and the token refreshed.
        run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap();
        assert_eq!(
            offered.borrow().as_slice(),
            ["sk-ant-ort01-test"],
            "the expired token was refreshed with the stored refresh token"
        );
        assert_eq!(
            provider.backend.bearer_tokens.borrow().as_slice(),
            ["sk-ant-oat01-fresh"],
            "the request carried the refreshed token"
        );
    }

    /// BUG (reported): after the 401 above, re-running `login` did not help
    /// — the next turn failed identically. The stale in-process token was
    /// still returned, so the fresh credentials on disk were never read.
    /// A 401 now reports the rejected token to resolution, which drops it
    /// and prefers the re-`login`'d store.
    #[test]
    fn a_401_is_recovered_by_the_credentials_a_live_login_wrote() {
        // Turn 1's recovery refresh fails the way an expired refresh token
        // does in practice (`invalid_grant`), so the user sees the
        // actionable "login expired" error and goes to re-login.
        oauth::cache_test_hooks::arm(Err(400));
        let _guard = defer(oauth::cache_test_hooks::disarm);

        // The in-process token is *not* expired by the local clock — the
        // server rejected it anyway (revoked / expired server-side early).
        // Only the API's 401 can tell us, which is why recovery is driven
        // by the response rather than by `expires_at`.
        let start = Credentials {
            access_token: "sk-ant-oat01-test".into(),
            refresh_token: "sk-ant-ort01-test".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        };
        let disk: Rc<RefCell<Option<Credentials>>> = Rc::new(RefCell::new(Some(start)));
        let read_disk = Rc::clone(&disk);
        let write_disk = Rc::clone(&disk);
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                reject_tokens: RefCell::new(vec!["sk-ant-oat01-test".into()]),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| None))
        .with_credentials(
            Box::new(move || read_disk.borrow().clone()),
            Box::new(move |c| *write_disk.borrow_mut() = Some(c.clone())),
        );

        // Turn 1: the server rejects the token. With nothing fresher on
        // disk and no armed token endpoint, the refresh fails — the user
        // sees the actionable error and goes to re-login.
        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        assert!(
            matches!(
                &err,
                Error::Provider {
                    code: ErrorCode::Auth,
                    ..
                }
            ),
            "unexpected: {err:?}"
        );

        // The user re-authenticates while Clanky is still running: `login`
        // writes a *different* token to the store. (The old token is still
        // the one in memory, and still the one the mock rejects.)
        *disk.borrow_mut() = Some(Credentials {
            access_token: "sk-ant-oat01-fresh".into(),
            refresh_token: "sk-ant-ort01-new".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        });

        // Turn 2, same process: the fresh store token is used — no restart,
        // no refresh, and the rejected token is never offered again.
        let (chunks, done) = run_chat(
            &mut provider,
            &request(
                "claude-haiku-4-5-20251001",
                vec![ChatMessage::user("list 5 numbers")],
            ),
        );
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "1,2,3,4,5");
        assert_eq!(done.unwrap().finish_reason, FinishReason::Stop);
        assert_eq!(
            provider.backend.bearer_tokens.borrow().as_slice(),
            ["sk-ant-oat01-test", "sk-ant-oat01-fresh"],
            "the rejected token was replaced by the re-login'd one"
        );
    }

    /// A 401 on a token the store still holds (no re-login happened) is
    /// recovered by refreshing: the server's rejection is authoritative,
    /// so the token is not handed back even though the clock says it lives.
    #[test]
    fn a_401_on_a_locally_live_token_triggers_a_refresh() {
        oauth::cache_test_hooks::arm(Ok(r#"{"access_token":"sk-ant-oat01-fresh",
            "refresh_token":"sk-ant-ort01-rotated","expires_in":28800}"#));
        let _guard = defer(oauth::cache_test_hooks::disarm);

        let start = Credentials {
            access_token: "sk-ant-oat01-test".into(),
            refresh_token: "sk-ant-ort01-test".into(),
            expires_at: auth::now_ms() + 3_600_000,
            refresh_token_expires_at: None,
        };
        let disk: Rc<RefCell<Option<Credentials>>> = Rc::new(RefCell::new(Some(start)));
        let read_disk = Rc::clone(&disk);
        let write_disk = Rc::clone(&disk);
        let offered: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                reject_tokens: RefCell::new(vec!["sk-ant-oat01-test".into()]),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| None))
        .with_credentials(
            Box::new(move || read_disk.borrow().clone()),
            Box::new(move |c| *write_disk.borrow_mut() = Some(c.clone())),
        );
        provider.refresh_tokens_offered = Some(offered.clone());

        // The first attempt 401s, the refresh succeeds, and the retry with
        // the new token goes through — the user never sees the 401.
        run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap();
        assert_eq!(offered.borrow().as_slice(), ["sk-ant-ort01-test"]);
        assert_eq!(
            provider.backend.bearer_tokens.borrow().as_slice(),
            ["sk-ant-oat01-test", "sk-ant-oat01-fresh"],
            "the rejected attempt, then the refreshed retry"
        );
    }

    /// A rejected API key is reported, never retried: a re-resolution
    /// cannot fix it, and the server's message is the actionable one
    /// (invariant: don't second-guess the provider).
    #[test]
    fn a_rejected_api_key_is_reported_without_a_retry() {
        let mut provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                post_error: Some(crate::backend::BackendError::new(
                    Some(401),
                    r#"{"error":{"message":"invalid x-api-key"}}"#,
                )),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(|| Some("sk-ant-api03-test".into())))
        .with_credentials(Box::new(|| None), Box::new(|_| {}));

        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Provider { code, message, .. } => {
                assert_eq!(code, ErrorCode::Auth);
                assert!(message.contains("invalid x-api-key"), "{message}");
            }
            other => panic!("unexpected: {other}"),
        }
        assert_eq!(
            provider.backend.posts.borrow().len(),
            1,
            "one attempt, no retry"
        );
    }

    /// A key that appears mid-session is not used for a retry: the request
    /// body was built with the bearer identity, so the bearer 401 is
    /// reported rather than sent on the key path with the wrong identity.
    #[test]
    fn a_key_appearing_mid_session_does_not_capture_a_bearer_retry() {
        let _guard = defer(oauth::cache_test_hooks::disarm);
        let disk: Rc<RefCell<Option<Credentials>>> = Rc::new(RefCell::new(Some(test_creds())));
        let read_disk = Rc::clone(&disk);
        let key: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let read_key = Rc::clone(&key);
        let provider = AnthropicProvider::new(
            MockBackend {
                sse: payloads(STREAM_BASIC),
                reject_tokens: RefCell::new(vec!["sk-ant-oat01-test".into()]),
                ..Default::default()
            },
            "https://api.anthropic.com",
        )
        .with_api_key(Box::new(move || read_key.borrow().clone()))
        .with_credentials(
            Box::new(move || read_disk.borrow().clone()),
            Box::new(|_| {}),
        );

        // Auth resolves (bearer), then a key appears before the 401 is
        // handled — the retry must not switch paths.
        let auth = provider.current_auth().unwrap();
        assert!(auth.bearer_token().is_some());
        *key.borrow_mut() = Some("sk-ant-api03-test".into());

        let err = provider
            .with_auth_mode(&auth, "chat completion", |auth| {
                crate::backend::Backend::post_stream(
                    &provider.backend,
                    "https://api.anthropic.com/v1/messages",
                    auth,
                    "{}",
                )
                .map(|_| ())
            })
            .unwrap_err();
        assert!(
            matches!(
                &err,
                Error::Provider {
                    code: ErrorCode::Auth,
                    ..
                }
            ),
            "unexpected: {err:?}"
        );
        assert!(
            provider.backend.api_keys.borrow().is_empty(),
            "the bearer-built body must not go out on the key path"
        );
    }

    // --- error mapping ---------------------------------------------------

    #[test]
    fn stream_errors_surface_as_backend_errors() {
        let mut provider = provider(Vec::new());
        provider.backend.post_error =
            Some(crate::backend::BackendError::new(Some(429), "rate limited"));
        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Provider {
                code, retryable, ..
            } => {
                assert_eq!(code, ErrorCode::RateLimit);
                assert!(retryable);
            }
            other => panic!("unexpected: {other}"),
        }
    }

    #[test]
    fn a_malformed_event_is_a_protocol_error() {
        let mut provider = provider(vec!["{not json}".into()]);
        let err = run_chat(
            &mut provider,
            &request("claude-haiku-4-5-20251001", vec![ChatMessage::user("hi")]),
        )
        .1
        .unwrap_err();
        match err {
            Error::Protocol(message) => {
                assert!(message.contains("malformed stream event"), "{message}")
            }
            other => panic!("unexpected: {other}"),
        }
    }

    #[test]
    fn the_first_event_parses_and_message_stop_terminates() {
        // Adapter-level sanity for the state the provider drives.
        let mut state = StreamState::default();
        let mut terminal = false;
        for payload in payloads(STREAM_BASIC) {
            let event: StreamEvent = serde_json::from_str(payload.trim()).unwrap();
            if matches!(
                state.ingest(&event, &mut |_| {}),
                adapter::StreamOutcome::Stopped
            ) {
                terminal = true;
                break;
            }
        }
        assert!(terminal, "message_stop must be terminal");
    }

    /// The live acceptance check (M23 session 2's exit criterion, the
    /// headline win): a real tool loop against the configured model, where
    /// round 2's history carries round 1's thinking blocks verbatim. The
    /// spike's degradation signal is `output_tokens_details.thinking_tokens`
    /// in `message_delta` — **absent** when the API silently disabled
    /// thinking for the follow-up round (today's pre-M23 behavior on the
    /// `4-x`/`4-6` models), **present** when thinking ran. Gated behind
    /// `M23_LIVE_ANTHROPIC=1` (plus credentials or `ANTHROPIC_API_KEY`) so
    /// CI stays offline-green.
    #[test]
    fn live_tool_loop_round2_keeps_thinking_on() {
        if std::env::var("M23_LIVE_ANTHROPIC").map(|v| v != "0") != Ok(true) {
            eprintln!("skipping: set M23_LIVE_ANTHROPIC=1 to run the live Anthropic check");
            return;
        }
        let mut provider = AnthropicProvider::from_env();
        let model = "claude-haiku-4-5-20251001";
        let thinking = clanky_protocol::Thinking {
            budget_tokens: Some(4096),
        };
        let bash = Tool {
            name: "bash".into(),
            description: Some("Run a shell command".into()),
            parameters: Some(json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            })),
        };

        // Round 1: give the model a reason to think and call the tool.
        let round1 = ChatRequest {
            model: model.into(),
            messages: vec![ChatMessage::user(
                "What is 17*23? Think briefly, then call the tool on the result.".to_string(),
            )],
            tools: Some(vec![bash.clone()]),
            sampling: None,
            thinking: Some(thinking),
        };
        let mut round1_chunks = Vec::new();
        let round1_done = provider
            .chat(&round1, &mut |c| round1_chunks.push(c))
            .expect("round 1");
        assert_eq!(round1_done.finish_reason, FinishReason::ToolCalls);
        let calls = round1_chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::ToolCallStart { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!calls.is_empty(), "round 1 must call the tool");
        let blocks: Vec<clanky_protocol::ThinkingBlock> = round1_chunks
            .iter()
            .filter_map(|c| match c {
                ChunkPayload::ThinkingBlock { block } => Some(block.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !blocks.is_empty(),
            "round 1 must emit signed thinking blocks to pass back"
        );

        // Round 2: the identical history a tool loop produces, blocks
        // attached (session 2's change). The passback signal is the
        // `thinking_tokens` detail riding round 2's usage — but Usage has
        // no such field, so read it off the raw stream instead: the last
        // `message_delta` before `message_stop`.
        let round2_messages = vec![
            round1.messages[0].clone(),
            ChatMessage::Assistant {
                content: round1_chunks
                    .iter()
                    .filter_map(|c| match c {
                        ChunkPayload::Text { text } => Some(text.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
                thinking: Some(blocks.clone()),
                tool_calls: Some(vec![clanky_protocol::ToolCall {
                    id: calls[0].0.clone(),
                    name: calls[0].1.clone(),
                    arguments: json!({"command": "echo 391"}),
                }]),
            },
            ChatMessage::tool(calls[0].0.clone(), "391"),
        ];
        let round2 = ChatRequest {
            model: model.into(),
            messages: round2_messages,
            tools: Some(vec![bash]),
            sampling: None,
            thinking: Some(thinking),
        };
        // Drive the request through the backend directly so the raw SSE
        // events stay readable (`chat` folds usage into the protocol type,
        // which drops `output_tokens_details`).
        let auth = provider.current_auth().expect("auth");
        let body = adapter::build_request_body(
            model,
            &round2.messages,
            round2.tools.as_deref(),
            round2.sampling.as_ref(),
            round2.thinking,
            true,
            adapter::Identity::from(&auth),
        )
        .expect("request body");
        let payloads = crate::backend::Backend::post_stream(
            &provider.backend,
            &provider.url("v1/messages"),
            &auth,
            &body,
        )
        .expect("round 2 stream");
        let mut last_usage = None;
        for payload in payloads {
            let payload = payload.expect("stream event");
            let trimmed = payload.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(trimmed)
                && event["type"] == "message_delta"
            {
                last_usage = event["usage"].get("output_tokens_details").cloned();
            }
        }
        let details = last_usage.unwrap_or_else(|| {
            panic!(
                "round 2's message_delta carries no output_tokens_details: thinking was \
                 silently disabled — the degradation bug this milestone closes"
            )
        });
        // A present-but-zero detail means the API answered and kept its
        // output accounting (the model may simply have chosen not to think
        // on this easy follow-up round); the degradation signal the spike
        // measured is the *absent* field, which the unwrap_or_else above
        // catches. Zero is a pass with a note.
        let thinking_tokens = details["thinking_tokens"].as_u64().unwrap_or(0);
        if thinking_tokens == 0 {
            eprintln!(
                "note: round 2 reported thinking_tokens = 0 ({details}); the passback was \
                 accepted either way, and the field being present is the non-degraded shape"
            );
        }

        // The mirror image: the same round 2 history *without* the blocks
        // (pre-M23 behavior) shows the degradation signal — on the models
        // where the degradation exists. On the lucky models (the `5-5`
        // family and the configured haiku) thinking stays on either way, so
        // this half only asserts the passback request itself was accepted.
        let degraded_messages = round2
            .messages
            .iter()
            .map(|m| match m {
                ChatMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => ChatMessage::Assistant {
                    content: content.clone(),
                    thinking: None,
                    tool_calls: tool_calls.clone(),
                },
                other => other.clone(),
            })
            .collect();
        let degraded = ChatRequest {
            messages: degraded_messages,
            ..round2.clone()
        };
        let body = adapter::build_request_body(
            model,
            &degraded.messages,
            degraded.tools.as_deref(),
            degraded.sampling.as_ref(),
            degraded.thinking,
            true,
            adapter::Identity::from(&auth),
        )
        .expect("request body");
        let payloads = crate::backend::Backend::post_stream(
            &provider.backend,
            &provider.url("v1/messages"),
            &auth,
            &body,
        )
        .expect("degraded round 2 stream");
        let mut degraded_usage = None;
        for payload in payloads {
            let payload = payload.expect("stream event");
            let trimmed = payload.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(trimmed)
                && event["type"] == "message_delta"
            {
                degraded_usage = event["usage"].get("output_tokens_details").cloned();
            }
        }
        eprintln!(
            "note: without passback, output_tokens_details = {degraded_usage:?} \
             (absent ⇒ thinking silently off on the 4-x models; present ⇒ lucky model)"
        );
    }
}
