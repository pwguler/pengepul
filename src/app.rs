mod codex_ws;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use async_stream::try_stream;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt, TryStreamExt};
use serde_json::{Value, json};
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};

use crate::accounts::{
    AccountManager, RefreshPolicy, RefreshPolicyKind, RefreshSource, ToggleError, ToggleOutcome,
};
use crate::admin_report::{status_json, usage_json};
use crate::cloaking_versions::{CliVersions, codex_release, effective, npm_latest};
use crate::config::{BodyLimit, Config, RotationMode};
use crate::masquerade::{masquerade_request, restore_tool_use_names};
use crate::models::{
    FetchedModels, MakerPool, ModelCatalog, antigravity_static_models, grok_static_models,
    parse_anthropic, parse_antigravity, parse_codex, parse_openai, upstream_model,
};
use crate::oauth::{
    refresh_anthropic_tokens, refresh_antigravity_tokens, refresh_codex_tokens, refresh_grok_tokens,
};
use crate::quota::{self, QuotaSnapshot};
use crate::streaming::{
    AnthropicStreamState, AntigravityChunkState, ChatStreamState, ResponsesStreamState,
    anthropic_sse_to_chat, anthropic_sse_to_responses, chat_response_delta, chat_sse_to_anthropic,
    cut_chat_stream, drain_complete_sse_events, finish_chat_response, finish_chat_stream,
    finish_sse_events, responses_sse_to_anthropic, responses_sse_to_chat, sse,
};
use crate::threads::{Stored, StreamingReply, ThreadLedger, Turn};
use crate::tokens::{Peak, load_peak, save_peak};
use crate::translate::{
    anthropic_to_chat_request, anthropic_to_openai, anthropic_to_responses,
    anthropic_to_responses_request, chat_to_anthropic_message, chat_to_responses_message,
    chat_to_responses_request, gemini_usage, openai_to_anthropic, responses_to_anthropic,
    responses_to_anthropic_message, responses_to_chat_completion, responses_to_chat_request,
};
use crate::types::{AvailableAccount, ProviderId, ProviderKind, UsageData};
use crate::upstream::{
    ANTHROPIC_BASE_URL, ANTIGRAVITY_BASE_URL, ANTIGRAVITY_GENERATE_PATH, ANTIGRAVITY_MODELS_PATH,
    ANTIGRAVITY_STREAM_PATH, ANTIGRAVITY_VERSION, CODEX_BASE_URL, CODEX_DEFAULT_CLI_VERSION,
    CODEX_MODELS_PATH, CODEX_RESPONSES_PATH, GROK_CHAT_BASE_URL, Threading, VersionFloor,
    anthropic_headers, anthropic_messages_wire, anthropic_usage_headers, antigravity_envelope,
    antigravity_headers, antigravity_headers_for, antigravity_retry_delay, antigravity_unwrap,
    codex_headers, generic_base_url, generic_chat_headers, generic_headers, grok_chat_headers,
    is_commandcode_host, learn_grok_client_version, normalize_codex_responses_body, resolve_beta,
    valid_commandcode_session,
};
use crate::utils::now_iso;
use crate::utils::sha256_hex;

const RATE_LIMIT_WINDOW: Duration = Duration::from_mins(1);
const RATE_LIMIT_MAX: u32 = 60;
/// The Output ceiling of a model no metadata describes: the smallest of any current
/// anthropic family, and above the largest thinking budget `reasoning_effort` derives.
const FALLBACK_OUTPUT_CEILING: u64 = 64_000;

pub type UpstreamFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<UpstreamJsonResponse>> + Send>>;
pub type UpstreamSseStream = Pin<Box<dyn Stream<Item = anyhow::Result<Bytes>> + Send>>;
pub type UpstreamSseFuture =
    Pin<Box<dyn Future<Output = anyhow::Result<UpstreamSseResponse>> + Send>>;
pub type ModelsFuture = Pin<Box<dyn Future<Output = anyhow::Result<FetchedModels>> + Send>>;
pub type CliVersionsFuture = Pin<Box<dyn Future<Output = anyhow::Result<CliVersions>> + Send>>;
pub type VersionFuture = Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>>;

#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    pub body: Value,
    pub request_headers: BTreeMap<String, String>,
    pub account: AvailableAccount,
    pub config: Arc<Config>,
    /// The conversation the request belongs to, by the key Rotation prefers an Account by:
    /// the session the harness named, its `prompt_cache_key`, or a hash of its cacheable
    /// prefix. A chat call to an `opencode.ai` host sends a hash of it as
    /// `x-opencode-session`; Command Code sends the explicitly named session unchanged.
    pub conversation: String,
    /// How an anthropic Messages request uses a message thread. `body` is the conversation
    /// whole either way; what is sent of it, and under which beta set, is the Upstream
    /// client's to write. Every other call is [`Threading::Plain`].
    pub threading: Threading,
}

impl UpstreamRequest {
    fn codex_response_headers(&self, stream: bool) -> BTreeMap<String, String> {
        let mut headers = codex_headers(&self.account, stream, &self.config);
        codex_ws::session_headers(&mut headers, &self.request_headers, &self.body);
        headers
    }
}

#[derive(Debug, Clone)]
pub struct UpstreamJsonResponse {
    pub status: StatusCode,
    pub body: Value,
    /// How long the upstream asked to be left alone (`retry-after-ms` or `retry-after`).
    pub retry_hint: Option<Duration>,
    /// The quota the response's own headers reported, when it carried any.
    /// Taken on every outcome, including an error: a 429's headers say where
    /// the account's windows stand, which is exactly what an operator needs.
    pub quota: Option<QuotaSnapshot>,
}

pub struct UpstreamSseResponse {
    pub status: StatusCode,
    pub body: UpstreamSseStream,
    /// How long the upstream asked to be left alone (`retry-after-ms` or `retry-after`).
    pub retry_hint: Option<Duration>,
    /// The quota the response's own headers reported; see
    /// [`UpstreamJsonResponse::quota`].
    pub quota: Option<QuotaSnapshot>,
}

pub trait UpstreamClient: Send + Sync {
    fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture;
    fn anthropic_messages_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture;
    fn anthropic_count_tokens(&self, request: UpstreamRequest) -> UpstreamFuture;
    fn codex_responses(&self, request: UpstreamRequest) -> UpstreamFuture;
    fn codex_responses_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture;
    /// A configured OpenAI-compatible endpoint's Chat Completions call. The
    /// request carries the resolved base URL in its config; the body is a plain
    /// chat completion.
    fn generic_chat(&self, request: UpstreamRequest) -> UpstreamFuture;
    fn generic_chat_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture;

    /// Grok build's Chat Completions relay, over a pooled subscription
    /// session. Default: unavailable, so harnesses that never serve grok
    /// (test upstreams, alternate clients) need no stub — a request that
    /// reaches one is answered with an error, not silence.
    fn grok_chat(&self, request: UpstreamRequest) -> UpstreamFuture {
        let _ = request;
        Box::pin(async { anyhow::bail!("no grok upstream") })
    }

    fn grok_chat_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let _ = request;
        Box::pin(async { anyhow::bail!("no grok upstream") })
    }

    /// Antigravity's Cloud Code Assist generate call, over a pooled Google
    /// subscription. The body crossing this boundary is the Antigravity
    /// envelope and the reply is the upstream's own (`{"response": <Gemini>}`
    /// or an error): the route wraps and translates, so the wire shapes are
    /// tested with the route and the client only sends bytes.
    fn antigravity_generate(&self, request: UpstreamRequest) -> UpstreamFuture {
        let _ = request;
        Box::pin(async { anyhow::bail!("no antigravity upstream") })
    }

    fn antigravity_generate_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let _ = request;
        Box::pin(async { anyhow::bail!("no antigravity upstream") })
    }

    /// The Antigravity Hub release its updater manifest names. Default: no
    /// source, so a client that never serves antigravity makes no call.
    fn fetch_antigravity_version(&self) -> VersionFuture {
        Box::pin(async { anyhow::bail!("no antigravity version source") })
    }
    fn fetch_models(
        &self,
        kind: ProviderKind,
        account: AvailableAccount,
        config: Arc<Config>,
    ) -> ModelsFuture;
    /// The CLI versions the vendors currently ship, for Cloaking to present. A client
    /// with no version source reports an error; the relay then keeps what it has.
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        Box::pin(async { anyhow::bail!("no cli version source") })
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    /// What the vendors are known to ship, and `config` with those versions applied;
    /// the latter is what every upstream call sees. Replaced whole when a fetch moves
    /// a version.
    cloaking: Arc<StdRwLock<Cloaking>>,
    body_limit: BodyLimit,
    upstream: Arc<dyn UpstreamClient>,
    account_managers: Arc<AccountManagers>,
    rate_limit_buckets: Arc<StdMutex<BTreeMap<String, RateLimitBucket>>>,
    catalog: Arc<StdRwLock<ModelCatalog>>,
    /// Where each anthropic conversation can continue, instead of resending itself.
    threads: Arc<crate::threads::ThreadLedger>,
    /// Process start, for the uptime `/admin/status` reports.
    started_at: Instant,
}

struct AccountManagers {
    anthropic: tokio::sync::Mutex<AccountManager>,
    codex: tokio::sync::Mutex<AccountManager>,
    grok: tokio::sync::Mutex<AccountManager>,
    antigravity: tokio::sync::Mutex<AccountManager>,
    generic: BTreeMap<String, tokio::sync::Mutex<AccountManager>>,
}

impl AccountManagers {
    fn pool(&self, provider: &ProviderId) -> Option<&tokio::sync::Mutex<AccountManager>> {
        Some(match provider.kind {
            ProviderKind::Anthropic => &self.anthropic,
            ProviderKind::Codex => &self.codex,
            ProviderKind::Grok => &self.grok,
            ProviderKind::Antigravity => &self.antigravity,
            ProviderKind::Generic => self.generic.get(provider.id.as_ref())?,
        })
    }

    /// Every Pool with the Provider it serves, built-ins first.
    fn pools(&self) -> Vec<(ProviderId, &tokio::sync::Mutex<AccountManager>)> {
        let mut pools = vec![
            (ProviderId::anthropic(), &self.anthropic),
            (ProviderId::codex(), &self.codex),
            (ProviderId::grok(), &self.grok),
            (ProviderId::antigravity(), &self.antigravity),
        ];
        pools.extend(
            self.generic
                .iter()
                .map(|(id, manager)| (ProviderId::generic(id.as_str()), manager)),
        );
        pools
    }
}

#[derive(Clone)]
struct StreamAccounting {
    state: AppState,
    provider: ProviderId,
    account: AvailableAccount,
    /// The upstream model name: what per-model counters are keyed by.
    model: String,
    /// Cleared once an outcome is recorded. While set, this request is
    /// still owed one, and `Drop` pays it: a client that hangs up
    /// mid-stream drops the generator at its last `yield`, so the code
    /// after the loop never runs. Without the guard the request is not
    /// counted at all (ARCHITECTURE, "A counter counts outcomes, never
    /// attempts").
    owed: Arc<AtomicBool>,
}

impl StreamAccounting {
    /// Mark the outcome settled, so `Drop` does not record a second one.
    fn settle(&self) {
        self.owed.store(false, Ordering::SeqCst);
    }
}

impl Drop for StreamAccounting {
    fn drop(&mut self) {
        if !self.owed.swap(false, Ordering::SeqCst) {
            return;
        }
        // Drop is sync and the recorders are async: hand the work to the
        // runtime rather than blocking here.
        let state = self.state.clone();
        let provider = self.provider.clone();
        let account = self.account.clone();
        // A Refusal, not a failure: the account was serving a 2xx stream
        // when the client hung up. Cooling it down would walk a healthy
        // account up the failure cooldown every time a harness cancels a
        // generation (CONTEXT.md, Refusal).
        tokio::spawn(async move {
            record_provider_refusal(&state, &provider, &account).await;
        });
    }
}

#[derive(Debug, Clone)]
struct RateLimitBucket {
    count: u32,
    reset_at: Instant,
}

#[derive(Debug, Clone)]
struct AppError {
    status: StatusCode,
    message: String,
    error_type: Option<&'static str>,
    provider: Option<ProviderId>,
}

impl AppError {
    fn simple(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            error_type: None,
            provider: None,
        }
    }

    fn provider(
        status: StatusCode,
        message: impl Into<String>,
        error_type: &'static str,
        provider: ProviderId,
    ) -> Self {
        Self {
            status,
            message: message.into(),
            error_type: Some(error_type),
            provider: Some(provider),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let mut error = serde_json::Map::new();
        error.insert("message".to_string(), Value::String(self.message));
        if let Some(error_type) = self.error_type {
            error.insert("type".to_string(), Value::String(error_type.to_string()));
        }
        if let Some(provider) = self.provider {
            error.insert("provider".to_string(), Value::String(provider.to_string()));
        }
        (self.status, Json(json!({"error": error}))).into_response()
    }
}

#[derive(Debug, Clone, Default)]
struct HttpUpstreamClient {
    client: reqwest::Client,
}

impl UpstreamClient for HttpUpstreamClient {
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let npm = send_get(
                client.clone(),
                CLAUDE_CLI_REGISTRY_URL.to_string(),
                BTreeMap::new(),
                CLI_VERSIONS_TIMEOUT_MS,
            )
            .await?;
            let github = send_get(
                client,
                CODEX_CLI_RELEASE_URL.to_string(),
                BTreeMap::from([
                    ("User-Agent".to_string(), "pengepul".to_string()),
                    (
                        "Accept".to_string(),
                        "application/vnd.github+json".to_string(),
                    ),
                ]),
                CLI_VERSIONS_TIMEOUT_MS,
            )
            .await?;
            Ok(CliVersions {
                claude: npm_latest(&npm),
                codex: codex_release(&github),
            })
        })
    }

    fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let stream = request
                .body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_ms = if stream {
                request.config.timeouts.stream_messages_ms
            } else {
                request.config.timeouts.messages_ms
            };
            let (headers, body) = anthropic_messages_wire(
                &request.body,
                &request.threading,
                &request.request_headers,
                &request.account,
                &request.config,
                stream,
                timeout_ms,
            );
            send_json(
                client,
                format!("{ANTHROPIC_BASE_URL}/v1/messages?beta=true"),
                headers,
                body,
                timeout_ms,
            )
            .await
        })
    }

    fn anthropic_messages_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let timeout_ms = request.config.timeouts.stream_messages_ms;
            let (headers, body) = anthropic_messages_wire(
                &request.body,
                &request.threading,
                &request.request_headers,
                &request.account,
                &request.config,
                true,
                timeout_ms,
            );
            send_stream(
                client,
                format!("{ANTHROPIC_BASE_URL}/v1/messages?beta=true"),
                headers,
                body,
                timeout_ms,
            )
            .await
        })
    }

    fn anthropic_count_tokens(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let model = request
                .body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("claude-sonnet-4-6");
            let headers = anthropic_headers(
                &request.account.token.access_token,
                false,
                request.config.timeouts.count_tokens_ms,
                model,
                &request.config,
                &request.request_headers,
                &request.body,
            );
            send_json(
                client,
                format!("{ANTHROPIC_BASE_URL}/v1/messages/count_tokens?beta=true"),
                headers,
                request.body,
                request.config.timeouts.count_tokens_ms,
            )
            .await
        })
    }

    fn codex_responses(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let stream = request
                .body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_ms = if stream {
                request.config.timeouts.stream_messages_ms
            } else {
                request.config.timeouts.messages_ms
            };
            send_json(
                client,
                format!("{CODEX_BASE_URL}{CODEX_RESPONSES_PATH}"),
                request.codex_response_headers(stream),
                request.body,
                timeout_ms,
            )
            .await
        })
    }

    fn codex_responses_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let client = self.client.clone();
        Box::pin(async move {
            send_stream(
                client,
                format!("{CODEX_BASE_URL}{CODEX_RESPONSES_PATH}"),
                request.codex_response_headers(true),
                request.body,
                request.config.timeouts.stream_messages_ms,
            )
            .await
        })
    }

    fn generic_chat(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let stream = request
                .body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_ms = if stream {
                request.config.timeouts.stream_messages_ms
            } else {
                request.config.timeouts.messages_ms
            };
            let base_url = generic_base_url(&request.config, &request.account.provider.id)
                .context("generic provider missing from config")?;
            send_json(
                client,
                format!("{base_url}/chat/completions"),
                generic_chat_headers(&request.account, &base_url, &request.conversation),
                request.body,
                timeout_ms,
            )
            .await
        })
    }

    fn generic_chat_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let base_url = generic_base_url(&request.config, &request.account.provider.id)
                .context("generic provider missing from config")?;
            send_stream(
                client,
                format!("{base_url}/chat/completions"),
                generic_chat_headers(&request.account, &base_url, &request.conversation),
                request.body,
                request.config.timeouts.stream_messages_ms,
            )
            .await
        })
    }

    fn grok_chat(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            let stream = request
                .body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_ms = if stream {
                request.config.timeouts.stream_messages_ms
            } else {
                request.config.timeouts.messages_ms
            };
            send_grok_json(client, &request.account, request.body, timeout_ms).await
        })
    }

    fn grok_chat_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let client = self.client.clone();
        Box::pin(async move {
            send_grok_stream(
                client,
                &request.account,
                request.body,
                request.config.timeouts.stream_messages_ms,
            )
            .await
        })
    }

    fn antigravity_generate(&self, request: UpstreamRequest) -> UpstreamFuture {
        let client = self.client.clone();
        Box::pin(async move {
            // The whole-reply path is only taken for a client that did not
            // stream, so its deadline is the whole-request one.
            let timeout_ms = request.config.timeouts.messages_ms;
            send_antigravity_json(
                client,
                ANTIGRAVITY_BASE_URL,
                &ANTIGRAVITY_VERSION,
                &request.account,
                request.body,
                timeout_ms,
            )
            .await
        })
    }

    fn antigravity_generate_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let client = self.client.clone();
        Box::pin(async move {
            send_antigravity_stream(
                client,
                ANTIGRAVITY_BASE_URL,
                &ANTIGRAVITY_VERSION,
                &request.account,
                request.body,
                request.config.timeouts.stream_messages_ms,
            )
            .await
        })
    }

    fn fetch_antigravity_version(&self) -> VersionFuture {
        let client = self.client.clone();
        Box::pin(async move { crate::upstream::fetch_antigravity_manifest_version(&client).await })
    }

    fn fetch_models(
        &self,
        kind: ProviderKind,
        account: AvailableAccount,
        config: Arc<Config>,
    ) -> ModelsFuture {
        let client = self.client.clone();
        let timeout = config.timeouts.count_tokens_ms;
        Box::pin(async move {
            match kind {
                ProviderKind::Generic => {
                    let base_url = generic_base_url(&config, &account.provider.id)
                        .context("generic provider missing from config")?;
                    let headers = generic_headers(&account);
                    let body =
                        send_get(client, format!("{base_url}/models"), headers, timeout).await?;
                    let stated = &config
                        .providers
                        .get(account.provider.id.as_ref())
                        .context("generic provider missing from config")?
                        .models;
                    Ok(parse_openai(&body, &account.provider, stated))
                }
                ProviderKind::Anthropic => {
                    let headers = BTreeMap::from([
                        (
                            "authorization".to_string(),
                            format!("Bearer {}", account.token.access_token),
                        ),
                        ("anthropic-version".to_string(), "2023-06-01".to_string()),
                        ("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()),
                    ]);
                    let body = send_get(client, anthropic_models_url(), headers, timeout).await?;
                    Ok(parse_anthropic(&body, &account.provider))
                }
                ProviderKind::Codex => {
                    let version = config
                        .cloaking
                        .codex
                        .get("cli-version")
                        .map_or(CODEX_DEFAULT_CLI_VERSION, String::as_str);
                    let url =
                        format!("{CODEX_BASE_URL}{CODEX_MODELS_PATH}?client_version={version}");
                    let headers = codex_headers(&account, false, &config);
                    let body = send_get(client, url, headers, timeout).await?;
                    Ok(parse_codex(&body, &account.provider))
                }
                // Grok's catalog is static — two models, known up front — so
                // the fetch is local and cannot fail.
                ProviderKind::Grok => Ok(grok_static_models()),
                // Antigravity's catalog is live: `fetchAvailableModels` keys a
                // map by model id. A failed fetch is an error, and the refresh
                // decides what stays advertised.
                ProviderKind::Antigravity => {
                    fetch_antigravity_models(client, ANTIGRAVITY_BASE_URL, &account, timeout).await
                }
            }
        })
    }
}

/// The antigravity catalog from `fetchAvailableModels` at `base`. An account
/// with no project cannot ask and gets the static floor. A failed fetch is an
/// error: the refresh keeps the last list, or shows the floor when none has
/// landed yet.
async fn fetch_antigravity_models(
    client: reqwest::Client,
    base: &str,
    account: &AvailableAccount,
    timeout_ms: u64,
) -> anyhow::Result<FetchedModels> {
    let Some(project) = account.token.project_id.clone() else {
        return Ok(antigravity_static_models());
    };
    let response = send_json(
        client,
        format!("{base}{ANTIGRAVITY_MODELS_PATH}"),
        antigravity_headers(account),
        json!({"project": project}),
        timeout_ms,
    )
    .await?;
    if !response.status.is_success() {
        anyhow::bail!("fetchAvailableModels returned {}", response.status);
    }
    let parsed = parse_antigravity(&response.body, &account.provider);
    if parsed.ids.is_empty() {
        anyhow::bail!("fetchAvailableModels listed no chat model");
    }
    Ok(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestRoute {
    Chat,
    Responses,
    Messages,
}

pub fn create_app(config: Config) -> Router {
    create_app_with_upstream(config, Arc::new(HttpUpstreamClient::default()))
}

pub fn create_app_with_upstream(config: Config, upstream: Arc<dyn UpstreamClient>) -> Router {
    if let Err(error) = crate::tokens::migrate_legacy_layout(&config.auth_dir) {
        tracing::warn!(?error, "legacy token layout migration failed");
    }
    let body_limit = config.body_limit;
    let account_managers = build_account_managers(&config);
    // Startup is one of the two moments the peak moves: a relay restarted after
    // a long idle spell records its best retained day before the buckets age out.
    let snapshots: Vec<Value> = account_managers
        .pools()
        .iter()
        .filter_map(|(_, manager)| manager.try_lock().ok().map(|manager| manager.snapshots()))
        .flatten()
        .collect();
    record_peak(&config.auth_dir, &snapshots);
    let mut catalog = ModelCatalog::default();
    catalog.set_allow(config.allow.clone());
    let config = Arc::new(config);
    let cloaking = Arc::new(StdRwLock::new(Cloaking::new(
        &config,
        CliVersions::load(&cli_versions_path(&config)),
    )));
    let state = AppState {
        config,
        cloaking,
        body_limit,
        upstream,
        account_managers: Arc::new(account_managers),
        rate_limit_buckets: Arc::new(StdMutex::new(BTreeMap::new())),
        catalog: Arc::new(StdRwLock::new(catalog)),
        threads: Arc::new(crate::threads::ThreadLedger::default()),
        started_at: Instant::now(),
    };

    // Keep the model catalog fresh off the request path. Requires a Tokio runtime, which
    // both `serve` (create_app runs inside block_on) and the tests (#[tokio::test]) provide.
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(model_catalog_refresh_loop(state.clone()));
        tokio::spawn(cli_versions_refresh_loop(state.clone()));
        if state.config.quota.poll {
            tokio::spawn(quota_poll_loop(state.clone()));
        }
    }

    // The two SDK families disagree on where `/v1` lives: OpenAI clients want it in the
    // base URL and append `/chat/completions`; Anthropic clients want it absent and append
    // `/v1/messages`. A base URL of `http://host:port/v1` therefore reaches Anthropic
    // routes as `/v1/v1/messages`. Mounting the API at both prefixes lets one documented
    // base URL serve every client. Exactly one duplicate is tolerated; `/v1/v1/v1` is 404.
    let responses_route = post(responses).merge(codex_ws::route(format!(
        "{}{CODEX_RESPONSES_PATH}",
        CODEX_BASE_URL.replacen("https:", "wss:", 1)
    )));
    let api = Router::new()
        .route("/models", get(models))
        .route("/chat/completions", post(chat_completions))
        .route("/responses", responses_route.clone())
        // OpenClaw's native ChatGPT transport appends /codex/responses.
        .route(CODEX_RESPONSES_PATH, responses_route)
        .route("/messages", post(messages))
        .route("/messages/count_tokens", post(count_tokens));
    // Compressed only here. These payloads are tens of kilobytes of JSON and a
    // dashboard reads them over a VPN, where a body that size is a body that can
    // stall. The inference API next door must never be compressed: a compressed
    // byte stream cannot be read chunk by chunk.
    let admin = Router::new()
        .route("/accounts", get(admin_accounts))
        .route("/status", get(admin_status))
        .route("/usage", get(admin_usage))
        .route("/reload", post(admin_reload))
        .route("/accounts/disable", post(admin_disable))
        .route("/accounts/enable", post(admin_enable))
        .layer(CompressionLayer::new());
    Router::new()
        .route("/health", get(health))
        .nest("/admin", admin)
        .nest("/v1", api.clone())
        .nest("/v1/v1", api)
        .with_state(state)
        // Next to CORS because it is the other cross-cutting request concern, and it has to
        // sit here rather than in a handler: the extractor reads the body first, so a limit
        // applied any later is applied after the memory has been spent (see
        // `extractor_body_limit`).
        .layer(extractor_body_limit(body_limit))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
                .allow_headers(Any),
        )
}

fn build_account_managers(config: &Config) -> AccountManagers {
    warn_unknown_priority_providers(config);
    warn_unknown_rotation_providers(config, &config.rotation);
    let mut anthropic = AccountManager::new(
        config.auth_dir.clone(),
        ProviderId::anthropic(),
        config.priority_for("anthropic"),
        config.rotation_for("anthropic"),
        |refresh_token| Box::pin(refresh_anthropic_tokens(refresh_token)),
        RefreshPolicy::default(),
    );
    let mut codex = AccountManager::new(
        config.auth_dir.clone(),
        ProviderId::codex(),
        config.priority_for("codex"),
        config.rotation_for("codex"),
        |refresh_token| Box::pin(refresh_codex_tokens(refresh_token)),
        RefreshPolicy {
            kind: RefreshPolicyKind::SinceLastRefresh,
            seconds: 8 * 24 * 60 * 60,
        },
    );
    // Grok access tokens live 6 h; the lead refreshes an hour before expiry.
    let mut grok = AccountManager::new(
        config.auth_dir.clone(),
        ProviderId::grok(),
        config.priority_for("grok"),
        config.rotation_for("grok"),
        |refresh_token| Box::pin(refresh_grok_tokens(refresh_token)),
        RefreshPolicy {
            kind: RefreshPolicyKind::ExpiresLead,
            seconds: 60 * 60,
        },
    );
    let _ = anthropic.load();
    let _ = codex.load();
    if let Some(profile) = &config.codex_routing {
        codex.configure_codex(profile.clone());
    }
    let _ = grok.load();
    // Google access tokens live an hour; the lead refreshes five minutes
    // before expiry, which is the room Google's own clients keep.
    let mut antigravity = AccountManager::new(
        config.auth_dir.clone(),
        ProviderId::antigravity(),
        config.priority_for("antigravity"),
        config.rotation_for("antigravity"),
        |refresh_token| Box::pin(refresh_antigravity_tokens(refresh_token)),
        RefreshPolicy {
            kind: RefreshPolicyKind::ExpiresLead,
            seconds: 5 * 60,
        },
    );
    let _ = antigravity.load();
    warn_unknown_priority_accounts("anthropic", &anthropic);
    warn_unknown_priority_accounts("codex", &codex);
    warn_unknown_priority_accounts("grok", &grok);
    warn_unknown_priority_accounts("antigravity", &antigravity);
    // One manager per configured provider; static keys never refresh, so the
    // callback exists only to satisfy the type and must never be called.
    let mut generic = BTreeMap::new();
    for id in config.providers.keys() {
        let mut manager = AccountManager::new(
            config.auth_dir.clone(),
            ProviderId::generic(id.clone()),
            config.priority_for(id),
            config.rotation_for(id),
            |_refresh_token| Box::pin(async { anyhow::bail!("static keys do not refresh") }),
            RefreshPolicy {
                kind: RefreshPolicyKind::Never,
                seconds: 0,
            },
        );
        let _ = manager.load();
        warn_unknown_priority_accounts(id, &manager);
        generic.insert(id.clone(), tokio::sync::Mutex::new(manager));
    }
    tracing::info!(
        anthropic = anthropic.account_count(),
        codex = codex.account_count(),
        grok = grok.account_count(),
        antigravity = antigravity.account_count(),
        generic = generic.len(),
        "loaded provider accounts"
    );
    AccountManagers {
        anthropic: tokio::sync::Mutex::new(anthropic),
        codex: tokio::sync::Mutex::new(codex),
        grok: tokio::sync::Mutex::new(grok),
        antigravity: tokio::sync::Mutex::new(antigravity),
        generic,
    }
}

/// A `priority:` entry naming a Provider this relay does not serve. Warned, never refused:
/// a mis-keyed entry is cosmetic, and failing the load over it would turn a typo into an
/// outage (AC-1, account-priority).
fn warn_unknown_priority_providers(config: &Config) {
    let known = config.known_providers();
    for provider_id in config
        .priority
        .keys()
        .filter(|id| !known.contains(id.as_str()))
    {
        tracing::warn!(
            provider = %provider_id,
            "priority names a provider this relay does not serve; the entry decides nothing"
        );
    }
}

/// A `rotation:` entry naming a Provider this relay does not serve, warned in the words the
/// `priority:` warning uses and never refused (round-robin-rotation AC-1). It takes the map
/// rather than the config because a reload reads the map afresh and checks it here again.
fn warn_unknown_rotation_providers(config: &Config, rotation: &BTreeMap<String, RotationMode>) {
    let known = config.known_providers();
    for provider_id in rotation.keys().filter(|id| !known.contains(id.as_str())) {
        tracing::warn!(
            provider = %provider_id,
            "rotation names a provider this relay does not serve; the entry decides nothing"
        );
    }
}

/// A `priority:` entry naming an Account the Pool holds no record of. Warned for the same
/// reason, and kept in the map: an Account added by a later login picks its number up.
fn warn_unknown_priority_accounts(provider_id: &str, manager: &AccountManager) {
    for email in manager.unknown_priorities() {
        tracing::warn!(
            provider = %provider_id,
            account = %email,
            "priority names an account this pool does not hold; a reload or restart that adds it applies it"
        );
    }
}

/// Where an idle account's quota can be read, per Provider. A pool outside
/// this list has no quota source the relay knows, and is never polled.
#[derive(Clone, Copy)]
enum QuotaSource {
    CodexUsage,
    AnthropicUsage,
    OpenCodeUsage,
    CommandCodeBilling,
}

/// How often the loop looks for work. Each account is polled at most once per
/// configured interval, so this is a cheap in-memory check, not a request.
const QUOTA_POLL_TICK: Duration = Duration::from_mins(1);

/// The floor between two polls of the same account, however urgent the reason.
/// A window that just rolled is worth a call; an endpoint that keeps failing
/// is not worth one a minute, so a failed attempt waits out this floor.
const QUOTA_ATTEMPT_FLOOR: Duration = Duration::from_mins(5);

const QUOTA_POLL_TIMEOUT_MS: u64 = 30_000;

/// The source for a Provider, gated on the host its configured base URL names.
/// The relay polls a vendor's own usage route, so a configured endpoint that
/// merely speaks the same dialect is not assumed to have one.
fn quota_source(provider: &ProviderId, config: &Config) -> Option<QuotaSource> {
    match provider.kind {
        ProviderKind::Anthropic => Some(QuotaSource::AnthropicUsage),
        ProviderKind::Generic => {
            let host = url::Url::parse(&config.providers.get(provider.id.as_ref())?.base_url)
                .ok()?
                .host_str()?
                .to_ascii_lowercase();
            if host == "api.commandcode.ai" {
                Some(QuotaSource::CommandCodeBilling)
            } else if host == "opencode.ai" || host.ends_with(".opencode.ai") {
                Some(QuotaSource::OpenCodeUsage)
            } else {
                None
            }
        }
        ProviderKind::Codex => Some(QuotaSource::CodexUsage),
        ProviderKind::Grok | ProviderKind::Antigravity => None,
    }
}

/// `scheme://host[:port]`, for a vendor whose usage routes live beside the
/// configured API base rather than under it.
fn origin_of(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// What one idle account's quota is, read from the vendor's own route. `None`
/// when the call failed or answered nothing usable: a poll that learned
/// nothing must never overwrite numbers an earlier observation produced.
async fn poll_quota_snapshot(
    client: &reqwest::Client,
    provider: &ProviderId,
    config: &Config,
    account: &AvailableAccount,
) -> Option<QuotaSnapshot> {
    let source = quota_source(provider, config)?;
    let observed_at = now_iso();
    match source {
        QuotaSource::CodexUsage => {
            let body = send_get(
                client.clone(),
                format!("{CODEX_BASE_URL}/wham/usage"),
                codex_headers(account, false, config),
                QUOTA_POLL_TIMEOUT_MS,
            )
            .await
            .ok()?;
            quota::codex_usage(&body, &observed_at)
        }
        QuotaSource::AnthropicUsage => {
            let body = send_get(
                client.clone(),
                format!("{ANTHROPIC_BASE_URL}/api/oauth/usage"),
                anthropic_usage_headers(&account.token.access_token, config),
                QUOTA_POLL_TIMEOUT_MS,
            )
            .await
            .ok()?;
            quota::anthropic_usage(&body, &observed_at)
        }
        QuotaSource::OpenCodeUsage => {
            let base = config.providers.get(provider.id.as_ref())?.base_url.clone();
            let body = send_get(
                client.clone(),
                format!("{}/usage", base.trim_end_matches('/')),
                generic_headers(account),
                QUOTA_POLL_TIMEOUT_MS,
            )
            .await
            .ok()?;
            quota::opencode_usage(&body, &observed_at)
        }
        QuotaSource::CommandCodeBilling => {
            let origin = origin_of(&config.providers.get(provider.id.as_ref())?.base_url)?;
            let credits = send_get(
                client.clone(),
                format!("{origin}/alpha/billing/credits"),
                generic_headers(account),
                QUOTA_POLL_TIMEOUT_MS,
            )
            .await
            .ok()?;
            // The plan id and the period end size and date the monthly pool.
            // A failed lookup leaves the run's windows usable rather than
            // losing the whole poll.
            let subscription = send_get(
                client.clone(),
                format!("{origin}/alpha/billing/subscriptions"),
                generic_headers(account),
                QUOTA_POLL_TIMEOUT_MS,
            )
            .await
            .ok()
            .and_then(|body| body.get("data").cloned());
            quota::commandcode_usage(&credits, subscription.as_ref(), &observed_at)
        }
    }
}

/// Ask each covered vendor for the accounts whose quota the relay has not
/// observed recently. One poll per account per interval, at the vendor's own
/// route, with the account's own credential.
async fn poll_quota(
    state: &AppState,
    attempts: &mut std::collections::BTreeMap<(String, String), Instant>,
) {
    let Ok(client) = reqwest::Client::builder().build() else {
        return;
    };
    let config = cloaked_config(state);
    let now = unix_now_seconds();
    let fresh_seconds =
        i64::try_from(config.quota.poll_minutes.saturating_mul(60)).unwrap_or(i64::MAX);
    for (provider, manager) in state.account_managers.pools() {
        if quota_source(&provider, &config).is_none() {
            continue;
        }
        let candidates = manager.lock().await.quota_candidates(fresh_seconds, now);
        for email in candidates {
            let key = (provider.to_string(), email.clone());
            if attempts
                .get(&key)
                .is_some_and(|last| last.elapsed() < QUOTA_ATTEMPT_FLOOR)
            {
                continue;
            }
            attempts.insert(key, Instant::now());
            // Refresh first: an idle account's OAuth token expires long before
            // its quota does, and a poll with a dead token answers 401.
            if !manager
                .lock()
                .await
                .quota_due(&email, fresh_seconds, unix_now_seconds())
            {
                continue;
            }
            let Ok(Some(account)) =
                AccountManager::refreshed_account(manager, &email, RefreshSource::Background).await
            else {
                tracing::debug!(provider = %provider, "quota poll could not refresh the account");
                continue;
            };
            if let Some(snapshot) = poll_quota_snapshot(&client, &provider, &config, &account).await
            {
                tracing::debug!(provider = %provider,
                    source = %snapshot.source, "quota polled");
                manager.lock().await.record_quota(&email, snapshot);
            } else {
                tracing::debug!(provider = %provider,
                    "quota poll returned nothing usable");
            }
        }
    }
}

/// The polling loop. It looks for work once a minute and polls an account when
/// its snapshot is due: no snapshot, older than the configured interval, or
/// describing a window that has rolled. The first check waits, because a relay
/// that just restarted is about to serve the requests whose headers answer the
/// same question for free. Jitter keeps a second relay from polling in lockstep
/// with this one.
async fn quota_poll_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(30)).await;
    let mut attempts = std::collections::BTreeMap::new();
    loop {
        poll_quota(&state, &mut attempts).await;
        let jitter = Duration::from_secs(rand::random_range(0..15));
        tokio::time::sleep(QUOTA_POLL_TICK + jitter).await;
    }
}

fn unix_now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

const MODEL_CATALOG_TTL: Duration = Duration::from_mins(15);

const CLAUDE_CLI_REGISTRY_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-code";
const CODEX_CLI_RELEASE_URL: &str = "https://api.github.com/repos/openai/codex/releases/latest";
const CLI_VERSIONS_TIMEOUT_MS: u64 = 30_000;
const CLI_VERSIONS_TTL: Duration = Duration::from_hours(24);
const CLI_VERSIONS_RETRY: Duration = Duration::from_hours(1);

fn cli_versions_path(config: &Config) -> std::path::PathBuf {
    config.auth_dir.join("cloaking-versions.json")
}

struct Cloaking {
    known: CliVersions,
    config: Arc<Config>,
}

impl Cloaking {
    fn new(config: &Config, known: CliVersions) -> Self {
        Self {
            config: cloak_versions(config, &known),
            known,
        }
    }
}

/// `config` with Cloaking's versions raised to the fetched ones where those are newer.
fn cloak_versions(config: &Config, fetched: &CliVersions) -> Arc<Config> {
    let mut cloaked = config.clone();
    cloaked.cloaking.cli_version = effective(&config.cloaking.cli_version, fetched.claude.as_ref());
    let codex_floor = config
        .cloaking
        .codex
        .get("cli-version")
        .map_or(CODEX_DEFAULT_CLI_VERSION, String::as_str);
    cloaked.cloaking.codex.insert(
        "cli-version".to_string(),
        effective(codex_floor, fetched.codex.as_ref()),
    );
    Arc::new(cloaked)
}

/// The config every upstream call is built from.
fn cloaked_config(state: &AppState) -> Arc<Config> {
    state
        .cloaking
        .read()
        .expect("cloaking lock poisoned")
        .config
        .clone()
}

/// Keep Cloaking's versions at what the vendors ship. The first fetch runs as soon as
/// the relay is up; a success sleeps a day, a failure retries within the hour.
async fn cli_versions_refresh_loop(state: AppState) {
    loop {
        let interval = if refresh_cli_versions(&state).await {
            CLI_VERSIONS_TTL
        } else {
            CLI_VERSIONS_RETRY
        };
        tokio::time::sleep(interval).await;
    }
}

async fn refresh_cli_versions(state: &AppState) -> bool {
    let fetched = match state.upstream.fetch_cli_versions().await {
        Ok(fetched) => fetched,
        Err(error) => {
            tracing::warn!(?error, "cli version fetch failed");
            return false;
        }
    };
    // A field the registry did not yield keeps its last known value: a bad body must
    // never move a version backwards or blank the cache.
    let (known, changed) = {
        let mut cloaking = state.cloaking.write().expect("cloaking lock poisoned");
        let known = CliVersions {
            claude: fetched.claude.or(cloaking.known.claude),
            codex: fetched.codex.or(cloaking.known.codex),
        };
        let next = Cloaking::new(&state.config, known.clone());
        let changed = next.config.cloaking != cloaking.config.cloaking;
        *cloaking = next;
        (known, changed)
    };
    if changed {
        let config = cloaked_config(state);
        tracing::info!(
            claude = %config.cloaking.cli_version,
            codex = %config.cloaking.codex.get("cli-version").map_or("", String::as_str),
            "cloaking versions updated"
        );
    }
    if let Err(error) = known.save(&cli_versions_path(&state.config)) {
        tracing::warn!(?error, "cli version cache write failed");
    }
    true
}

async fn model_catalog_refresh_loop(state: AppState) {
    loop {
        refresh_model_catalog(&state).await;
        tokio::time::sleep(MODEL_CATALOG_TTL).await;
    }
}

async fn refresh_model_catalog(state: &AppState) {
    for kind in [
        ProviderKind::Anthropic,
        ProviderKind::Codex,
        // Grok's list is static, but it enters the catalog through the same
        // fetch so /v1/models and routing see it like any provider's.
        ProviderKind::Grok,
        // Antigravity's list is fetched from Cloud Code Assist; until one
        // lands, the pool advertises the static floor.
        ProviderKind::Antigravity,
    ] {
        let Some(account) = catalog_account(state, kind).await else {
            continue;
        };
        // The Hub release the antigravity `User-Agent` names drifts. It is read
        // beside the catalog, so it is asked for only while the pool has an
        // account and again on every refresh after a boot without network, on
        // a task of its own: the catalog never waits on it.
        if kind == ProviderKind::Antigravity {
            // Dropping the handle detaches the task; nothing waits on it.
            drop(crate::upstream::spawn_version_refresh(
                &tokio::runtime::Handle::current(),
                &ANTIGRAVITY_VERSION,
                state.upstream.fetch_antigravity_version(),
                crate::upstream::ANTIGRAVITY_MANIFEST_TIMEOUT,
            ));
            // An account with no project cannot ask for a catalog; it shows
            // the floor, which is not a list the upstream gave.
            if account.token.project_id.is_none() {
                let mut catalog = state.catalog.write().expect("catalog lock poisoned");
                if !catalog.lists(kind) {
                    catalog.set_floor(kind, antigravity_static_models());
                }
                continue;
            }
        }
        match state
            .upstream
            .fetch_models(kind, account, cloaked_config(state))
            .await
        {
            Ok(FetchedModels { ids, metadata }) => {
                let mut catalog = state.catalog.write().expect("catalog lock poisoned");
                catalog.set_direct(kind, FetchedModels::with_metadata(ids, metadata));
                warn_unmatched_allow(&catalog, &ProviderId::for_kind(kind));
            }
            Err(error) => {
                tracing::warn!(
                    provider = kind.canonical_id(),
                    ?error,
                    "model list fetch failed"
                );
                // Before any live list has landed, antigravity advertises its
                // floor (AC-2); a live list, once there, is never replaced (F7).
                if kind == ProviderKind::Antigravity {
                    let mut catalog = state.catalog.write().expect("catalog lock poisoned");
                    if !catalog.lists(kind) {
                        catalog.set_floor(kind, antigravity_static_models());
                    }
                }
            }
        }
    }
    // Configured providers: one fetch each, advertised under their own prefix.
    for provider_id in state.config.providers.keys() {
        let provider = ProviderId::generic(provider_id.clone());
        let Some(account) = catalog_account_id(state, &provider).await else {
            continue;
        };
        match state
            .upstream
            .fetch_models(ProviderKind::Generic, account, cloaked_config(state))
            .await
        {
            Ok(FetchedModels { ids, metadata }) => {
                let mut catalog = state.catalog.write().expect("catalog lock poisoned");
                catalog.set_generic(provider_id, FetchedModels::with_metadata(ids, metadata));
                warn_unmatched_allow(&catalog, &provider);
            }
            Err(error) => {
                tracing::warn!(provider = provider_id, ?error, "model list fetch failed");
            }
        }
    }
}

/// An allow-list entry the Upstream does not list is never advertised, so a typo would
/// otherwise show only as a model that is missing.
fn warn_unmatched_allow(catalog: &ModelCatalog, provider: &ProviderId) {
    let unmatched = catalog.unmatched_allow(provider);
    if !unmatched.is_empty() {
        tracing::warn!(
            provider = %provider,
            ?unmatched,
            "allow entries name no model the upstream lists"
        );
    }
}

async fn catalog_account(state: &AppState, kind: ProviderKind) -> Option<AvailableAccount> {
    if kind == ProviderKind::Generic {
        return None;
    }
    let pool = state.account_managers.pool(&ProviderId::for_kind(kind))?;
    let email = pool.lock().await.next_account()?.token.email;
    AccountManager::refreshed_account(pool, &email, RefreshSource::Background)
        .await
        .ok()
        .flatten()
}

/// An account for a configured provider's model fetch: static keys never refresh.
async fn catalog_account_id(state: &AppState, provider: &ProviderId) -> Option<AvailableAccount> {
    let manager = state.account_managers.generic.get(provider.id.as_ref())?;
    manager.lock().await.next_account()
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// `/admin/accounts?days=N`: how many local days of per-account history each
/// record carries. The default is the store's own retention.
#[derive(Debug, serde::Deserialize)]
struct AccountsQuery {
    days: Option<usize>,
}

/// The oldest date a `days`-long window ending today holds, as `YYYY-MM-DD`.
fn window_cutoff(days: usize) -> String {
    let back = i64::try_from(days.saturating_sub(1)).unwrap_or(0);
    (chrono::Local::now() - chrono::Duration::days(back))
        .format("%Y-%m-%d")
        .to_string()
}

async fn admin_accounts(
    State(state): State<AppState>,
    Query(query): Query<AccountsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = require_api_key(&state, &headers, false) {
        return error.into_response();
    }

    let cutoff = window_cutoff(
        query
            .days
            .unwrap_or(usize::try_from(crate::tokens::RETENTION_DAYS).unwrap_or(90))
            .clamp(1, 90),
    );
    let mut pools = Vec::new();
    for (provider, manager) in state.account_managers.pools() {
        let manager = manager.lock().await;
        pools.push((
            provider,
            manager.snapshots_since(&cutoff),
            manager.rotation(),
        ));
    }
    let peak = record_peak(
        &state.config.auth_dir,
        &pools
            .iter()
            .flat_map(|(_, snapshots, _)| snapshots.iter().cloned())
            .collect::<Vec<_>>(),
    );
    let providers: serde_json::Map<String, Value> = pools
        .iter()
        .map(|(provider, snapshots, rotation)| {
            (provider.to_string(), provider_entry(snapshots, *rotation))
        })
        .collect();

    Json(json!({
        "providers": providers,
        "peak": peak.map(|peak| json!({"date": peak.date, "tokens": peak.tokens})),
        "generated_at": now_iso()
    }))
    .into_response()
}

/// Every pool's snapshots, with the provider that holds them: one shape for
/// both report handlers, so the two cannot disagree about what a pool is.
async fn pool_snapshots(state: &AppState) -> Vec<(String, Vec<Value>)> {
    let mut pools = Vec::new();
    for (provider, manager) in state.account_managers.pools() {
        pools.push((provider.to_string(), manager.lock().await.snapshots()));
    }
    pools
}

/// The dashboard's health block: build, uptime, where the relay listens, and
/// what each pool can serve.
async fn admin_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = require_api_key(&state, &headers, false) {
        return error.into_response();
    }
    let pools = pool_snapshots(&state).await;
    let address = format!("{}:{}", state.config.host, state.config.port);
    let uptime_seconds = state.started_at.elapsed().as_secs();
    Json(status_json(
        &pools,
        env!("CARGO_PKG_VERSION"),
        uptime_seconds,
        &address,
        &crate::utils::local_today(),
    ))
    .into_response()
}

#[derive(Debug, serde::Deserialize)]
struct UsageQuery {
    days: Option<usize>,
}

/// The dashboard's usage window: requests and tokens per local day over every
/// pool. `days` defaults to 30 and is bounded to what the store can hold.
async fn admin_usage(
    State(state): State<AppState>,
    Query(query): Query<UsageQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = require_api_key(&state, &headers, false) {
        return error.into_response();
    }
    let days = query.days.unwrap_or(30).clamp(1, 90);
    let snapshots: Vec<Value> = pool_snapshots(&state)
        .await
        .into_iter()
        .flat_map(|(_, accounts)| accounts)
        .collect();
    let peak = record_peak(&state.config.auth_dir, &snapshots);
    Json(usage_json(
        &snapshots,
        peak.as_ref(),
        days,
        &crate::utils::local_today(),
    ))
    .into_response()
}

/// The relay's all-time peak: the stored one, raised to the best day the
/// snapshots still retain, every account of every Pool summed. Written only
/// when raised, so the file never goes down (status-is-health AC-8). A write
/// that fails is logged: losing it costs a figure, never a request.
fn record_peak(auth_dir: &std::path::Path, snapshots: &[Value]) -> Option<Peak> {
    let mut days: BTreeMap<String, i64> = BTreeMap::new();
    for day in snapshots
        .iter()
        .filter_map(|account| account.get("days").and_then(Value::as_array))
        .flatten()
    {
        let Some(date) = day.get("date").and_then(Value::as_str) else {
            continue;
        };
        let field = |key: &str| day.get(key).and_then(Value::as_i64).unwrap_or(0);
        *days.entry(date.to_string()).or_default() += field("inputTokens")
            + field("outputTokens")
            + field("cacheReadInputTokens")
            + field("cacheCreationInputTokens");
    }
    let best = days
        .into_iter()
        .filter(|(_, tokens)| *tokens > 0)
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)))
        .map(|(date, tokens)| Peak { date, tokens });
    // One reader-writer at a time: two payloads built at once must not both read
    // the old peak and land their writes in the wrong order.
    let _guard = PEAK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stored = match load_peak(auth_dir) {
        Ok(stored) => stored,
        Err(error) => {
            // Unreadable is not absent: leave the file for the operator and report
            // only what the buckets hold.
            tracing::warn!(
                ?error,
                "the relay's peak file is unreadable; leaving it in place"
            );
            return best;
        }
    };
    match (stored, best) {
        (Some(stored), Some(best)) if best.tokens <= stored.tokens => Some(stored),
        (stored, None) => stored,
        (_, Some(best)) => {
            if let Err(error) = save_peak(auth_dir, &best) {
                tracing::warn!(?error, "failed to record the relay's peak day");
            }
            Some(best)
        }
    }
}

/// Serializes the peak's read-compare-write across concurrent payload builds.
static PEAK_LOCK: StdMutex<()> = StdMutex::new(());

/// One provider's entry in the payload: its accounts, how many there are, and how the Pool
/// hands out new conversations.
///
/// The count is the list's own length rather than a separate call, because the
/// header and the per-pool lines read the count while the view prints the list:
/// a count that disagreed with what is listed is the disagreement the header
/// exists to prevent (usage-after-removal). The rotation sits beside the records rather than
/// in them: a round-robin Pool's records keep their Priority pair, and this field is what
/// says nothing reads it (round-robin-rotation AC-9).
fn provider_entry(accounts: &[Value], rotation: RotationMode) -> Value {
    json!({"account_count": accounts.len(), "accounts": accounts, "rotation": rotation})
}

#[derive(Clone, Copy)]
enum Toggle {
    Disable,
    Enable,
}

async fn admin_disable(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    admin_toggle(&state, &headers, &body, Toggle::Disable).await
}

async fn admin_enable(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    admin_toggle(&state, &headers, &body, Toggle::Enable).await
}

/// The one Pool an admin request's account belongs to: the Pool it names, or the
/// only Pool holding the id (disable-an-account AC-6).
async fn resolve_pool<'a>(
    state: &'a AppState,
    account: &str,
    named: Option<&str>,
) -> Result<(ProviderId, &'a tokio::sync::Mutex<AccountManager>), AppError> {
    let pools = state.account_managers.pools();
    if let Some(named) = named
        && !pools
            .iter()
            .any(|(provider, _)| provider.to_string() == named)
    {
        // A mistyped `--provider` is the operator's error to fix, not the account's.
        let known = pools
            .iter()
            .map(|(provider, _)| provider.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AppError::simple(
            StatusCode::NOT_FOUND,
            format!("no pool {named}; pools: {known}"),
        ));
    }
    let mut holders = Vec::new();
    for (provider, manager) in pools {
        if named.is_some_and(|named| named != provider.to_string()) {
            continue;
        }
        if manager.lock().await.holds(account) {
            holders.push((provider, manager));
        }
    }
    match holders.len() {
        0 => Err(AppError::simple(
            StatusCode::NOT_FOUND,
            format!(
                "no account {account} in {}; `pengepul accounts` lists them",
                named.unwrap_or("any pool")
            ),
        )),
        1 => Ok(holders.remove(0)),
        _ => {
            let holding = holders
                .iter()
                .map(|(provider, _)| provider.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(AppError::simple(
                StatusCode::CONFLICT,
                format!("{account} is in more than one pool ({holding}); name one with --provider"),
            ))
        }
    }
}

/// Disable or enable one account, found by id across every Pool, or in the one
/// Pool the body names (disable-an-account AC-6, AC-14). The Pool's lock is held
/// for the rename, which is what keeps a Refresh from writing the credential back
/// under it (AC-13).
async fn admin_toggle(
    state: &AppState,
    headers: &HeaderMap,
    body: &[u8],
    toggle: Toggle,
) -> Response {
    if let Err(error) = require_api_key(state, headers, false) {
        return error.into_response();
    }
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let Some(account) = request
        .get("account")
        .and_then(Value::as_str)
        .filter(|account| !account.is_empty())
    else {
        return AppError::simple(
            StatusCode::BAD_REQUEST,
            "the body must be JSON naming an `account`",
        )
        .into_response();
    };
    let named = request.get("provider").and_then(Value::as_str);
    let (provider, manager) = match resolve_pool(state, account, named).await {
        Ok(pool) => pool,
        Err(error) => return error.into_response(),
    };

    let result = {
        let mut manager = manager.lock().await;
        match toggle {
            Toggle::Disable => manager.disable(account),
            Toggle::Enable => manager.enable(account),
        }
    };
    match result {
        Ok(outcome) => {
            let needs_login = matches!(
                outcome,
                ToggleOutcome::NeedsLogin
                    | ToggleOutcome::Enabled { needs_login: true }
                    | ToggleOutcome::CooldownCleared { needs_login: true }
            );
            let mut body = json!({
                "account": account,
                "provider": provider.to_string(),
                "outcome": outcome.as_str(),
                "needs_login": needs_login,
                "login": login_command(&provider),
            });
            if let ToggleOutcome::Disabled { enabled_left } = outcome {
                body["enabled_left"] = json!(enabled_left);
            }
            Json(body).into_response()
        }
        Err(ToggleError::NotFound) => AppError::simple(
            StatusCode::NOT_FOUND,
            format!("no account {account} in {provider}; `pengepul accounts` lists them"),
        )
        .into_response(),
        Err(ToggleError::NoCredential) => AppError::simple(
            StatusCode::CONFLICT,
            format!(
                "{account}'s credential is gone; run `{}` to bring it back",
                login_command(&provider)
            ),
        )
        .into_response(),
        Err(ToggleError::Io(error)) => {
            // The client learns which credential failed and the log learns why, as a refused
            // reload does.
            tracing::warn!(
                %provider,
                %account,
                error = %format_args!("{error:#}"),
                "account disable or enable failed: the credential could not be renamed"
            );
            AppError::simple(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to rename {account}'s credential; see the relay log"),
            )
            .into_response()
        }
    }
}

/// The login that restores an account of this Provider: a configured Provider
/// holds static keys, which `login` takes only with `--key`.
fn login_command(provider: &ProviderId) -> String {
    if provider.kind == ProviderKind::Generic {
        format!("pengepul login --provider {provider} --key <key>")
    } else {
        format!("pengepul login --provider {provider}")
    }
}

async fn admin_reload(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = require_api_key(&state, &headers, false) {
        return error.into_response();
    }

    // First, so a config that no longer loads refuses the reload before anything changes.
    if let Some(path) = &state.config.path {
        let reread = match crate::config::reread_config(path) {
            Ok(reread) => reread,
            Err(error) => {
                // The chain can quote values from the file, a Local API key or an upstream token
                // among them, so it goes to the log the operator reads and never to the client.
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "reload refused: the config file does not load, and the config in force stays"
                );
                return config_reload_refused("the config file does not load; see the relay log");
            }
        };
        // A configured Provider serves until a restart, so its allow list cannot leave with
        // its entry.
        if let Some(gone) = state
            .config
            .providers
            .keys()
            .find(|id| !reread.providers.contains_key(*id))
        {
            tracing::warn!(
                provider = %gone,
                "reload refused: the config drops a provider that serves until a restart"
            );
            return config_reload_refused(&format!(
                "providers: {gone} serves until a restart and is gone from the config; restart to remove it"
            ));
        }
        // Nothing is refused past this point, so the two keys apply together or not at all.
        // Each Pool takes the rotation the file holds now (round-robin-rotation AC-8).
        warn_unknown_rotation_providers(&state.config, &reread.rotation);
        for (provider, manager) in state.account_managers.pools() {
            manager
                .lock()
                .await
                .set_rotation(reread.rotation_for(&provider.id));
        }
        state
            .catalog
            .write()
            .expect("catalog lock poisoned")
            .set_allow(reread.allow);
    }

    // Every pool is reloaded here, built-ins included, from the one list of
    // pools. A hand-written list is what let first grok's and then
    // antigravity's fresh login be silently ignored: the token file was
    // replaced, reload reported nothing, and the relay kept serving the stale
    // credential until a restart.
    // Every pool reloads before any error is reported, so one unreadable
    // directory cannot keep a fresh login in another pool out of rotation.
    let mut reloaded = serde_json::Map::new();
    let mut first_failure = None;
    for (provider, manager) in state.account_managers.pools() {
        match manager.lock().await.reload() {
            Ok(value) => {
                reloaded.insert(provider.to_string(), value);
            }
            // The first failure is logged where it is answered; the rest here.
            Err(error) if first_failure.is_some() => {
                tracing::warn!(%provider, error = %error_chain(&error), "account pool reload failed");
            }
            Err(error) => first_failure = Some((provider, error)),
        }
    }

    // Reloading accounts can add a provider that now has credentials to fetch
    // models with; that holds for the pools that reloaded even when one failed.
    let refresh_state = state.clone();
    tokio::spawn(async move { refresh_model_catalog(&refresh_state).await });
    if let Some((provider, error)) = first_failure {
        return accounts_reload_failed(&provider, &error);
    }

    Json(json!({"reloaded": reloaded, "generated_at": now_iso()})).into_response()
}

fn config_reload_refused(reason: &str) -> Response {
    AppError::simple(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("failed to reload config: {reason}"),
    )
    .into_response()
}

/// The client learns which Pool failed and the log learns why, the same split a refused config
/// reload makes.
fn accounts_reload_failed(provider: &impl std::fmt::Display, error: &anyhow::Error) -> Response {
    tracing::warn!(
        %provider,
        error = %format_args!("{error:#}"),
        "account reload failed: the pool's credentials could not be read"
    );
    AppError::simple(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "failed to reload accounts: {provider}'s credentials could not be read; see the relay log"
        ),
    )
    .into_response()
}

async fn models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = require_api_key(&state, &headers, true) {
        return error.into_response();
    }

    let created = chrono::Utc::now().timestamp();
    let models = state
        .catalog
        .read()
        .expect("catalog lock poisoned")
        .advertised()
        .into_iter()
        .map(|model| {
            let mut entry = json!({
                "id": model.id,
                "object": "model",
                "created": created,
                "owned_by": model.provider.id.as_ref()
            });
            // Metadata is additive: known fields merge in, unknown ones stay omitted, and a
            // client reading only `id` sees the same shape as before.
            if let Some(metadata) = model.metadata.and_then(|m| serde_json::to_value(m).ok())
                && let (Some(entry), Some(extra)) = (entry.as_object_mut(), metadata.as_object())
            {
                entry.extend(extra.clone());
            }
            entry
        })
        .collect::<Vec<_>>();

    Json(json!({"object": "list", "data": models})).into_response()
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = match parse_request(&state, &headers, &body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if !non_empty_array(body.get("messages")) {
        return AppError::simple(
            StatusCode::BAD_REQUEST,
            "messages is required and must be a non-empty array",
        )
        .into_response();
    }
    route_provider_request(&state, &headers, &body, RequestRoute::Chat).await
}

// OpenClaw compresses native Responses requests before sending them.
// Bound decoded bytes independently of the extractor's wire-size limit.
fn decode_responses_zstd(body: &[u8], limit: BodyLimit) -> Result<Value, AppError> {
    use std::io::Read;
    let max = match limit {
        BodyLimit::Limited(bytes) => bytes,
        BodyLimit::Unlimited => u64::MAX,
    };
    let invalid = |_| AppError::simple(StatusCode::BAD_REQUEST, "invalid zstd body");
    let mut decoder = zstd::stream::read::Decoder::with_buffer(body).map_err(invalid)?;
    decoder.window_log_max(27).map_err(invalid)?;
    let mut payload = Vec::new();
    decoder
        .take(max.saturating_add(1))
        .read_to_end(&mut payload)
        .map_err(invalid)?;
    if payload.len() as u64 > max {
        return Err(AppError::simple(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        ));
    }
    serde_json::from_slice(&payload)
        .map_err(|_| AppError::simple(StatusCode::BAD_REQUEST, "invalid JSON body"))
}

async fn responses(State(state): State<AppState>, mut headers: HeaderMap, body: Bytes) -> Response {
    let parsed = if header_str(&headers, "content-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("zstd"))
    {
        if let Err(error) = require_api_key(&state, &headers, true)
            .and_then(|()| enforce_body_limit(&state, &headers))
        {
            return error.into_response();
        }
        headers.remove("content-encoding");
        headers.remove(CONTENT_LENGTH);
        let limit = state.body_limit;
        tokio::task::spawn_blocking(move || decode_responses_zstd(&body, limit))
            .await
            .unwrap_or_else(|_| {
                Err(AppError::simple(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "request decoder failed",
                ))
            })
    } else {
        parse_request(&state, &headers, &body)
    };
    let body = match parsed {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if body.get("input").is_none() && body.get("messages").is_none() {
        return AppError::simple(StatusCode::BAD_REQUEST, "input is required").into_response();
    }
    route_provider_request(&state, &headers, &body, RequestRoute::Responses).await
}

async fn messages(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let body = match parse_request(&state, &headers, &body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if !non_empty_array(body.get("messages")) {
        return AppError::simple(
            StatusCode::BAD_REQUEST,
            "messages is required and must be a non-empty array",
        )
        .into_response();
    }
    route_provider_request(&state, &headers, &body, RequestRoute::Messages).await
}

async fn count_tokens(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let body = match parse_request(&state, &headers, &body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let Some(model_id) = required_model(&body) else {
        return AppError::simple(StatusCode::BAD_REQUEST, "model is required").into_response();
    };
    let (provider, model) = match resolve_model(&state, model_id).await {
        Ok(resolved) => resolved,
        Err(error) => return error.into_response(),
    };
    if provider.kind != ProviderKind::Anthropic {
        return AppError::provider(
            StatusCode::NOT_IMPLEMENTED,
            format!("count_tokens is not supported for the {provider} provider"),
            "unsupported_endpoint_for_provider",
            provider.clone(),
        )
        .into_response();
    }
    let conversation = conversation_key(&headers, &body, RequestRoute::Messages);
    let account = match next_provider_account(&state, provider.clone(), &conversation).await {
        Ok(account) => account,
        Err(error) => return error.into_response(),
    };
    let body = body_with_model(&body, &model);
    match state
        .upstream
        .anthropic_count_tokens(UpstreamRequest {
            body,
            request_headers: headers_to_map(&headers),
            account: account.clone(),
            config: cloaked_config(&state),
            conversation,
            threading: Threading::Plain,
        })
        .await
    {
        Ok(response) => {
            record_provider_quota(&state, &provider, &account, response.quota.clone()).await;
            if response.status.is_success() {
                // Token counting bills no usage; the success still clears
                // the account's failure streak.
                record_provider_success(&state, &account, None, &model, None).await;
            } else {
                record_provider_failure(
                    &state,
                    &account,
                    response.status,
                    None,
                    response.retry_hint,
                )
                .await;
            }
            (response.status, Json(response.body)).into_response()
        }
        Err(error) => {
            record_provider_failure(
                &state,
                &account,
                StatusCode::BAD_GATEWAY,
                Some(&error_chain(&error)),
                None,
            )
            .await;
            upstream_error_response(provider, &error)
        }
    }
}

fn parse_request(state: &AppState, headers: &HeaderMap, body: &[u8]) -> Result<Value, AppError> {
    require_api_key(state, headers, true)?;
    enforce_body_limit(state, headers)?;
    serde_json::from_slice(body)
        .map_err(|_| AppError::simple(StatusCode::BAD_REQUEST, "invalid JSON body"))
}

/// The Provider a client's model id resolves to and the id that Provider is asked for, or the
/// 4xx that refuses it: an id nobody claims (400), a bare id its maker cannot serve (404, naming
/// the prefixed ids that can), or one outside its Provider's allow list (400).
async fn resolve_model(state: &AppState, model_id: &str) -> Result<(ProviderId, String), AppError> {
    // Whether the pool of the model's maker can serve now, read before the
    // catalog lock: the account managers are behind async locks.
    let origin = crate::models::bare_origin(model_id, &state.config.providers);
    let pool = match origin {
        Some(kind) => maker_pool(state, kind).await,
        None => MakerPool::Empty,
    };
    let catalog = state.catalog.read().expect("catalog lock poisoned");
    let provider = match catalog.resolve(model_id, &state.config.providers, pool) {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            return Err(AppError::simple(
                StatusCode::BAD_REQUEST,
                format!("unknown model: {model_id}"),
            ));
        }
        // Only a bare id with a maker is refused, so `origin` names who.
        Err(message) => {
            return Err(AppError {
                status: StatusCode::NOT_FOUND,
                message,
                error_type: Some("model_not_served"),
                provider: origin.map(ProviderId::for_kind),
            });
        }
    };
    let model = upstream_model(model_id, &provider);
    if !catalog.allows(&provider, model) {
        return Err(model_not_allowed(model_id, model, provider));
    }
    Ok((provider, model.to_string()))
}

/// A gateway can serve a body's `models` as fallbacks when `model` fails (openrouter does), and
/// a configured Provider's Chat body travels as the client wrote it, so each entry must be
/// allowed too.
fn check_fallback_models(
    state: &AppState,
    provider: &ProviderId,
    body: &Value,
) -> Result<(), AppError> {
    let Some(models) = body.get("models").filter(|models| !models.is_null()) else {
        return Ok(());
    };
    let catalog = state.catalog.read().expect("catalog lock poisoned");
    let entries = models
        .as_array()
        .map_or_else(|| vec![models], |entries| entries.iter().collect());
    for entry in entries {
        let name = entry
            .as_str()
            .map_or_else(|| entry.to_string(), str::to_string);
        if !catalog.allows(provider, &name) {
            return Err(model_not_allowed(&name, &name, provider.clone()));
        }
    }
    Ok(())
}

fn model_not_allowed(model_id: &str, model: &str, provider: ProviderId) -> AppError {
    AppError::provider(
        StatusCode::BAD_REQUEST,
        format!("model not allowed: {model_id} ({model} is not in the {provider} allow list)"),
        "model_not_allowed",
        provider,
    )
}

/// The parts of a client request routing needs: the provider its model
/// resolves to, the id the upstream is asked for, whether the client wants a
/// stream, and the conversation it belongs to.
struct ResolvedRequest {
    routing: Option<crate::accounts::routing::Route>,
    provider: ProviderId,
    model: String,
    client_wants_stream: bool,
    expected_choices: u64,
    /// Rotation's affinity key, which every upstream request carries too. Resolved once,
    /// before the attempt loop: the body does not change between attempts.
    conversation: String,
}

/// Resolve a client body to a routed request, or the error to return.
async fn resolve_route_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
) -> Result<ResolvedRequest, AppError> {
    let Some(model_id) = required_model(body) else {
        return Err(AppError::simple(
            StatusCode::BAD_REQUEST,
            "model is required",
        ));
    };
    let prefixed = state
        .config
        .codex_routing
        .as_ref()
        .and_then(|profile| profile.prefixed(model_id));
    let normalized = prefixed.map(|(_, model)| format!("codex/{model}"));
    let (provider, model) = resolve_model(state, normalized.as_deref().unwrap_or(model_id)).await?;
    let routing = (provider.kind == ProviderKind::Codex && state.config.codex_routing.is_some())
        .then(|| {
            crate::accounts::routing::Route::new(&model, prefixed.map(|(p, _)| p), headers, body)
        });
    check_fallback_models(state, &provider, body)?;
    let commandcode = provider.kind == ProviderKind::Generic
        && matches!(route, RequestRoute::Chat | RequestRoute::Messages)
        && generic_base_url(&state.config, &provider.id)
            .is_some_and(|base_url| is_commandcode_host(&base_url));
    let conversation = if commandcode {
        commandcode_session(headers, body).ok_or_else(|| {
            AppError::provider(
                StatusCode::BAD_REQUEST,
                "Command Code requires a stable session ID (1–256 printable ASCII characters)",
                "session_id_required",
                provider.clone(),
            )
        })?
    } else if provider.kind == ProviderKind::Codex {
        codex_ws::session(headers)
            .map_or_else(|| conversation_key(headers, body, route), str::to_owned)
    } else {
        conversation_key(headers, body, route)
    };
    Ok(ResolvedRequest {
        routing,
        model,
        client_wants_stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        expected_choices: if route == RequestRoute::Chat {
            body["n"].as_u64().unwrap_or(1).max(1)
        } else {
            1
        },
        conversation,
        provider,
    })
}

async fn route_provider_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
) -> Response {
    let request = match resolve_route_request(state, headers, body, route).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if let Some(q) = &request.routing {
        return profiled_codex(state, headers, body, route, &request, q).await;
    }
    let names_a_thread = body.get("thread").is_some_and(|thread| !thread.is_null());
    if route == RequestRoute::Messages
        && request.provider.kind == ProviderKind::Anthropic
        && names_a_thread
    {
        return thread_unsupported_response();
    }
    let ResolvedRequest {
        provider,
        model,
        conversation,
        ..
    } = &request;
    let attempts = provider_account_count(state, provider.clone()).await.max(1);
    log_cacheable_prefix(provider, route, model, conversation, body);
    let mut last_response = None;

    for _ in 0..attempts {
        let account = match next_provider_account(state, provider.clone(), conversation).await {
            Ok(account) => account,
            Err(error) if error.error_type == Some("token_refresh_failed") => {
                last_response = Some(error.into_response());
                continue;
            }
            Err(error) => return last_response.unwrap_or_else(|| error.into_response()),
        };
        let mut response = match provider.kind {
            ProviderKind::Generic => {
                // Chat Completions is the only dialect a configured endpoint
                // speaks, so Messages is translated onto it rather than
                // refused: a harness that speaks Messages is the reason the
                // relay exists. Responses has no client asking for it and
                // stays a Refusal.
                if matches!(route, RequestRoute::Chat | RequestRoute::Messages) {
                    route_generic_chat_request(state, headers, body, route, &request, &account)
                        .await
                } else {
                    return route_refusal(state, provider, &account, route).await;
                }
            }
            ProviderKind::Codex => {
                route_codex_request(state, headers, body, route, &request, &account).await
            }
            ProviderKind::Grok => {
                // Every inbound dialect translates onto the relay's chat
                // dialect, so nothing is refused here. A future route must
                // decide: Translation::between forces the choice.
                route_grok_request(state, headers, body, route, &request, &account).await
            }
            ProviderKind::Antigravity => {
                // Antigravity speaks Gemini; the route translates the client's
                // dialect onto Chat and Chat onto the Gemini envelope, so every
                // inbound dialect is served the same way grok serves it.
                route_antigravity_request(state, headers, body, route, &request, &account).await
            }
            ProviderKind::Anthropic => {
                route_anthropic_request(state, headers, body, route, &request, &account).await
            }
        };
        if !should_retry_upstream_status(response.status())
            && !is_account_scoped_billing_failure(state, provider.clone(), &account, &mut response)
                .await
        {
            return response;
        }
        // an account-scoped billing failure retries: a sibling account may still have credits
        last_response = Some(response);
    }

    last_response.unwrap_or_else(|| {
        AppError::provider(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no available {provider} account"),
            "no_account_for_provider",
            provider.clone(),
        )
        .into_response()
    })
}

/// The answer to a Messages request that names a `thread` of its own on the anthropic
/// Upstream, given before any Account is chosen. A thread lives on the Account that opened
/// it, and a client cannot choose the Account that serves its next turn, so the relay keeps
/// the threads and a client sends the conversation whole. This is the vendor's own code for
/// that, which its SDK thread helper and tool runner answer by doing exactly so.
fn thread_unsupported_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "thread: message threads are not supported through this relay; \
                            send the whole conversation without `thread`",
                "details": {"error_code": "thread_unsupported_request"}
            }
        })),
    )
        .into_response()
}

/// A dialect the provider cannot serve. A Refusal is an outcome: it counts
/// its own request (ADR-0015). Returning without recording one would lose
/// the request entirely, not merely unbalance the counters. It earns no
/// cooldown: a dialect the provider cannot serve is not the account's fault.
async fn route_refusal(
    state: &AppState,
    provider: &ProviderId,
    account: &AvailableAccount,
    route: RequestRoute,
) -> Response {
    record_provider_refusal(state, provider, account).await;
    AppError::provider(
        StatusCode::NOT_IMPLEMENTED,
        format!(
            "the {} dialect is not supported for the {provider} provider",
            route_name(route)
        ),
        "unsupported_endpoint_for_provider",
        provider.clone(),
    )
    .into_response()
}

/// What a built-in maker's pool can do now, for bare-id routing. The serving
/// count leaves Disabled accounts out, so a pool with none serving is either
/// all Disabled or empty.
async fn maker_pool(state: &AppState, kind: ProviderKind) -> MakerPool {
    let manager = match kind {
        ProviderKind::Anthropic => &state.account_managers.anthropic,
        ProviderKind::Codex => &state.account_managers.codex,
        ProviderKind::Grok => &state.account_managers.grok,
        ProviderKind::Antigravity => &state.account_managers.antigravity,
        ProviderKind::Generic => return MakerPool::Empty,
    };
    let manager = manager.lock().await;
    if manager.account_count() > 0 {
        MakerPool::Serving
    } else if manager.disabled_count() > 0 {
        MakerPool::AllDisabled
    } else {
        MakerPool::Empty
    }
}

async fn provider_account_count(state: &AppState, provider: ProviderId) -> usize {
    match state.account_managers.pool(&provider) {
        Some(pool) => pool.lock().await.account_count(),
        None => 0,
    }
}

fn should_retry_upstream_status(status: StatusCode) -> bool {
    // 501 is pengepul's own "unsupported route for provider" response, not a transient
    // upstream failure; retrying it would only re-generate the same error each pass.
    matches!(status.as_u16(), 401 | 403 | 429 | 500 | 502..=599)
}

/// Error strings that mark an upstream rejection as about the account's credit or quota
/// rather than the request itself. Credits live per account, so a sibling account may
/// still serve the request and it should fail over instead of failing the client.
const BILLING_FAILURE_MARKERS: [&str; 4] = [
    "insufficient credits",
    "insufficient_quota",
    "insufficient quota",
    "out of credits",
];

/// Whether a non-retryable-by-status upstream rejection is account-scoped billing —
/// credits live per account, so a sibling account may still serve the request. Records
/// the failure as billing when it matches. The response is buffered for the check and
/// rebuilt in place either way.
async fn is_account_scoped_billing_failure(
    state: &AppState,
    provider: ProviderId,
    account: &AvailableAccount,
    response: &mut Response,
) -> bool {
    let status = response.status();
    if status != StatusCode::BAD_REQUEST && status != StatusCode::PAYMENT_REQUIRED {
        return false;
    }
    record_billing_scoped_failure(state, provider, account, response).await
}

/// Buffer a 400/402 response and decide whether the upstream rejected this account's
/// balance rather than the request. When it matches, the failure is recorded as billing
/// (a long cooldown — credits do not return mid-session) and the request may fail over.
/// Returns the matched flag; the response is rebuilt in place either way.
async fn record_billing_scoped_failure(
    state: &AppState,
    provider: ProviderId,
    account: &AvailableAccount,
    response: &mut Response,
) -> bool {
    let (parts, body) = std::mem::take(response).into_parts();
    let Some(buffered) = axum::body::to_bytes(body, 64 * 1024).await.ok() else {
        *response = Response::from_parts(parts, Body::empty());
        return false;
    };
    let text = String::from_utf8_lossy(&buffered).to_ascii_lowercase();
    let billing = BILLING_FAILURE_MARKERS
        .iter()
        .any(|marker| text.contains(marker));
    if billing {
        // The 400/402 was already recorded as a Refusal by
        // `record_provider_failure`; this only adds the account health the
        // marker justifies, so one attempt keeps one outcome.
        record_billing_cooldown(
            state,
            &provider,
            account,
            &String::from_utf8_lossy(&buffered),
        )
        .await;
    }
    *response = Response::from_parts(parts, Body::from(buffered));
    billing
}

/// The route's display name for error messages ("Chat Completions" etc.).
fn route_name(route: RequestRoute) -> &'static str {
    match route {
        RequestRoute::Chat => "Chat Completions",
        RequestRoute::Responses => "Responses",
        RequestRoute::Messages => "Messages",
    }
}

/// Serve a Chat Completions request on a configured OpenAI-compatible endpoint.
/// The body goes upstream untouched (the endpoint speaks chat natively), stream
/// flag rewritten to what the client asked for.
async fn route_generic_chat_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    account: &AvailableAccount,
) -> Response {
    let model = request.model.as_str();
    let client_wants_stream = request.client_wants_stream;
    let mut upstream_body = upstream_request_body(ProviderKind::Generic, route, body, model);
    if let Some(object) = upstream_body.as_object_mut() {
        object.insert("stream".to_string(), Value::Bool(client_wants_stream));
    }
    if client_wants_stream {
        return match state
            .upstream
            .generic_chat_stream(UpstreamRequest {
                body: upstream_body,
                request_headers: headers_to_map(headers),
                account: account.clone(),
                config: cloaked_config(state),
                conversation: request.conversation.clone(),
                threading: Threading::Plain,
            })
            .await
        {
            Ok(response) => {
                let accounting = stream_accounting(
                    state,
                    account.provider.clone(),
                    account,
                    response.status,
                    response.retry_hint,
                    response.quota.clone(),
                    model,
                )
                .await;
                sse_upstream_response(
                    response,
                    account.provider.clone(),
                    route,
                    model,
                    request.expected_choices,
                    accounting,
                    Arc::new(BTreeMap::new()),
                )
            }
            Err(error) => {
                upstream_failure_response(state, account.provider.clone(), account, &error).await
            }
        };
    }
    match state
        .upstream
        .generic_chat(UpstreamRequest {
            body: upstream_body,
            request_headers: headers_to_map(headers),
            account: account.clone(),
            config: cloaked_config(state),
            conversation: request.conversation.clone(),
            threading: Threading::Plain,
        })
        .await
    {
        Ok(response) => {
            record_json_result(state, account.provider.clone(), account, &response, model).await;
            json_upstream_response(response, &account.provider, route, model, &BTreeMap::new())
        }
        Err(error) => {
            upstream_failure_response(state, account.provider.clone(), account, &error).await
        }
    }
}

async fn route_grok_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    account: &AvailableAccount,
) -> Response {
    let model = request.model.as_str();
    let client_wants_stream = request.client_wants_stream;
    // Chat Completions is the dialect grok build's relay speaks; every
    // inbound dialect translates onto it, like the generic path.
    let mut upstream_body = upstream_request_body(ProviderKind::Grok, route, body, model);
    if let Some(object) = upstream_body.as_object_mut() {
        object.insert("stream".to_string(), Value::Bool(client_wants_stream));
    }
    if client_wants_stream {
        return match state
            .upstream
            .grok_chat_stream(UpstreamRequest {
                body: upstream_body,
                request_headers: headers_to_map(headers),
                account: account.clone(),
                config: cloaked_config(state),
                conversation: request.conversation.clone(),
                threading: Threading::Plain,
            })
            .await
        {
            Ok(response) => {
                let accounting = stream_accounting(
                    state,
                    account.provider.clone(),
                    account,
                    response.status,
                    response.retry_hint,
                    response.quota.clone(),
                    model,
                )
                .await;
                sse_upstream_response(
                    response,
                    account.provider.clone(),
                    route,
                    model,
                    request.expected_choices,
                    accounting,
                    Arc::new(BTreeMap::new()),
                )
            }
            Err(error) => {
                upstream_failure_response(state, account.provider.clone(), account, &error).await
            }
        };
    }
    match state
        .upstream
        .grok_chat(UpstreamRequest {
            body: upstream_body,
            request_headers: headers_to_map(headers),
            account: account.clone(),
            config: cloaked_config(state),
            conversation: request.conversation.clone(),
            threading: Threading::Plain,
        })
        .await
    {
        Ok(response) => {
            record_json_result(state, account.provider.clone(), account, &response, model).await;
            json_upstream_response(response, &account.provider, route, model, &BTreeMap::new())
        }
        Err(error) => {
            upstream_failure_response(state, account.provider.clone(), account, &error).await
        }
    }
}

async fn route_antigravity_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    account: &AvailableAccount,
) -> Response {
    let model = request.model.as_str();
    let chat = upstream_request_body(ProviderKind::Antigravity, route, body, model);
    let upstream_body =
        match antigravity_envelope(&chat, model, account.token.project_id.as_deref()) {
            Ok(envelope) => envelope,
            Err(reason) => {
                // The relay's own refusal of the body: the account is not at fault.
                record_provider_refusal(state, &account.provider, account).await;
                return AppError::provider(
                    StatusCode::BAD_REQUEST,
                    reason,
                    "invalid_request_error",
                    account.provider.clone(),
                )
                .into_response();
            }
        };
    if request.client_wants_stream {
        return match state
            .upstream
            .antigravity_generate_stream(UpstreamRequest {
                body: upstream_body,
                request_headers: headers_to_map(headers),
                account: account.clone(),
                config: cloaked_config(state),
                conversation: request.conversation.clone(),
                threading: Threading::Plain,
            })
            .await
        {
            Ok(response) => {
                let accounting = stream_accounting(
                    state,
                    account.provider.clone(),
                    account,
                    response.status,
                    response.retry_hint,
                    response.quota.clone(),
                    model,
                )
                .await;
                sse_upstream_response(
                    response,
                    account.provider.clone(),
                    route,
                    model,
                    1,
                    accounting,
                    Arc::new(BTreeMap::new()),
                )
            }
            Err(error) => {
                upstream_failure_response(state, account.provider.clone(), account, &error).await
            }
        };
    }
    match state
        .upstream
        .antigravity_generate(UpstreamRequest {
            body: upstream_body,
            request_headers: headers_to_map(headers),
            account: account.clone(),
            config: cloaked_config(state),
            conversation: request.conversation.clone(),
            threading: Threading::Plain,
        })
        .await
    {
        Ok(response) => {
            let response = antigravity_json(response, model);
            record_json_result(state, account.provider.clone(), account, &response, model).await;
            json_upstream_response(response, &account.provider, route, model, &BTreeMap::new())
        }
        Err(error) => {
            upstream_failure_response(state, account.provider.clone(), account, &error).await
        }
    }
}

async fn route_codex_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    account: &AvailableAccount,
) -> Response {
    let model = request.model.as_str();
    let client_wants_stream = request.client_wants_stream;
    let mut body = upstream_request_body(ProviderKind::Codex, route, body, model);
    codex_ws::cache_key(&mut body, headers);
    // Chat clients such as Hermes and OpenClaw may send neither a session nor
    // a cache key. Reuse rotation affinity, hashed to fit the 64-byte session
    // header limit and keep any client-supplied identifiers opaque.
    if route == RequestRoute::Chat && body.get("prompt_cache_key").is_none() {
        body["prompt_cache_key"] = Value::String(sha256_hex(&request.conversation));
    }
    if client_wants_stream {
        return match state
            .upstream
            .codex_responses_stream(UpstreamRequest {
                body,
                request_headers: headers_to_map(headers),
                account: account.clone(),
                config: cloaked_config(state),
                conversation: request.conversation.clone(),
                threading: Threading::Plain,
            })
            .await
        {
            Ok(response) => {
                let accounting = stream_accounting(
                    state,
                    account.provider.clone(),
                    account,
                    response.status,
                    response.retry_hint,
                    response.quota.clone(),
                    model,
                )
                .await;
                sse_upstream_response(
                    response,
                    account.provider.clone(),
                    route,
                    model,
                    1,
                    accounting,
                    Arc::new(BTreeMap::new()),
                )
            }
            Err(error) => {
                upstream_failure_response(state, account.provider.clone(), account, &error).await
            }
        };
    }
    match state
        .upstream
        .codex_responses(UpstreamRequest {
            body,
            request_headers: headers_to_map(headers),
            account: account.clone(),
            config: cloaked_config(state),
            conversation: request.conversation.clone(),
            threading: Threading::Plain,
        })
        .await
    {
        Ok(response) => {
            record_json_result(state, account.provider.clone(), account, &response, model).await;
            json_upstream_response(response, &account.provider, route, model, &BTreeMap::new())
        }
        Err(error) => {
            upstream_failure_response(state, account.provider.clone(), account, &error).await
        }
    }
}

async fn route_anthropic_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    account: &AvailableAccount,
) -> Response {
    let model = request.model.as_str();
    // The Cloaking sanitizer rewrites a harness's tool names and bot-persona
    // system prompt so the Classifier reads the request as first-party Claude
    // Code. Every route reaches here as Messages, translated ones included. The
    // Classifier reads the body, not the client's dialect, so no route skips the
    // sanitizer (ADR-0028). The reverse map restores tool_use names in the
    // response.
    let masked_body = || {
        let mut upstream = upstream_request_body(ProviderKind::Anthropic, route, body, model);
        // Messages requires `max_tokens` and the other dialects do not, so a translated
        // request that names no limit is sent the model's Output ceiling (ADR-0035).
        if route != RequestRoute::Messages
            && let Some(object) = upstream.as_object_mut()
        {
            object.entry("max_tokens").or_insert_with(|| {
                let ceiling = state
                    .catalog
                    .read()
                    .expect("catalog lock poisoned")
                    .output_ceiling(ProviderKind::Anthropic, model);
                json!(ceiling.unwrap_or(FALLBACK_OUTPUT_CEILING))
            });
        }
        let (mut masked, reverse) = masquerade_request(&upstream);
        // A `thread` that names none asks for nothing, and the vendor is not asked to read
        // it. The relay's own thread crosses to the Upstream client as a fact, never in the body.
        if let Some(object) = masked.as_object_mut()
            && object.get("thread").is_some_and(Value::is_null)
        {
            object.remove("thread");
        }
        (masked, reverse)
    };
    let (masked, reverse) = masked_body();
    let tool_reverse = Arc::new(reverse);
    let threads = &state.threads;
    let account_key = account.token.email.as_str();

    // Only a Messages request is threaded. A translated one arrives here as Messages too,
    // but its reply goes back in another dialect than the one a thread is checked in. An
    // Account the vendor keeps declining threads on is not asked either, and is spared the
    // reading of the conversation that asking takes.
    let may_thread = route == RequestRoute::Messages
        && state.config.cloaking.message_threads
        && !threads.resting(account_key, Instant::now());
    // What names the conversation to the ledger. The beta set is one of the things a thread
    // may not change, so the set this request earns is part of it. A harness that names its
    // session keeps its threads apart from every other session's; one that names none is
    // told apart by what it sends, because Rotation's key for it moves as its opening grows
    // and a thread must not move with it.
    let ledger_turn = may_thread.then(|| {
        let beta = resolve_beta(model, &masked, &headers_to_map(headers));
        (
            named_session(headers, body).unwrap_or_default(),
            Turn::of(&masked, &beta),
        )
    });
    let mut threading = ledger_turn
        .as_ref()
        .map_or(Threading::Plain, |(session, turn)| {
            threads.plan(session, account_key, turn, Instant::now())
        });
    let mut whole = Some(masked);
    let mut declined = None;
    // A thread is the relay's own doing, so the vendor declining one is never the client's
    // error: the turn is sent again without that thread, down to no thread at all.
    let answer = loop {
        if may_thread {
            tracing::debug!(
                conversation = %request.conversation,
                threading = threading.label(),
                "message thread"
            );
        }
        let body = whole.take().unwrap_or_else(|| masked_body().0);
        let sent = send_anthropic(state, headers, account, request, body, threading.clone()).await;
        let mut answer = match sent {
            Ok(answer) => answer,
            Err(error) => {
                return upstream_failure_response(state, account.provider.clone(), account, &error)
                    .await;
            }
        };
        let Some((again, vendor)) = sent_again_as(&threading, &mut answer).await else {
            break answer;
        };
        // A fault is not the vendor declining: it says nothing of what the vendor takes,
        // so only a declined thread is held against the conversation.
        if answer.status().is_client_error() {
            tracing::debug!(
                conversation = %request.conversation,
                threading = threading.label(),
                vendor,
                "message thread declined"
            );
            declined = Some(vendor);
        } else {
            tracing::debug!(
                conversation = %request.conversation,
                threading = threading.label(),
                vendor,
                "message thread failed"
            );
        }
        threading = again;
    };
    // The vendor declined the thread and then took the turn plain, so it was the thread it
    // declined. Had it declined that too, the error would be the client's own, and would
    // say nothing about threads.
    if let (Some(vendor), Some((session, turn))) = (&declined, &ledger_turn)
        && threading == Threading::Plain
        && answer.status().is_success()
    {
        threads.go_plain(session, account_key, turn, Instant::now(), vendor);
    }
    let noted = ledger_turn.filter(|_| threading != Threading::Plain);
    anthropic_response(state, account, request, route, answer, tool_reverse, noted).await
}

/// What the vendor answered a Messages call with: whole, or as a stream.
enum Answer {
    Whole(UpstreamJsonResponse),
    Stream(UpstreamSseResponse),
}

/// The most of a stream that is read for the vendor's error, which is a short
/// JSON document.
const ERROR_LIMIT: usize = 64 * 1024;

impl Answer {
    fn status(&self) -> StatusCode {
        match self {
            Self::Whole(response) => response.status,
            Self::Stream(response) => response.status,
        }
    }

    /// The error the vendor answered with, or null. A streamed answer is read for it and
    /// not put back: the answer whose error is asked for is one the client never receives.
    async fn error(&mut self) -> Value {
        match self {
            Self::Whole(response) => response.body.clone(),
            Self::Stream(response) => {
                let mut read = Vec::new();
                while read.len() <= ERROR_LIMIT
                    && let Some(Ok(chunk)) = response.body.next().await
                {
                    read.extend_from_slice(&chunk);
                }
                serde_json::from_slice(&read).unwrap_or(Value::Null)
            }
        }
    }
}

/// One anthropic Messages call, whole or streamed as the client asked. `body` is the
/// conversation whole; `threading` tells the Upstream client how much of it the vendor
/// holds.
async fn send_anthropic(
    state: &AppState,
    headers: &HeaderMap,
    account: &AvailableAccount,
    request: &ResolvedRequest,
    body: Value,
    threading: Threading,
) -> anyhow::Result<Answer> {
    let upstream_request = UpstreamRequest {
        body,
        request_headers: headers_to_map(headers),
        account: account.clone(),
        config: cloaked_config(state),
        conversation: request.conversation.clone(),
        threading,
    };
    if request.client_wants_stream {
        state
            .upstream
            .anthropic_messages_stream(upstream_request)
            .await
            .map(Answer::Stream)
    } else {
        state
            .upstream
            .anthropic_messages(upstream_request)
            .await
            .map(Answer::Whole)
    }
}

/// Pass the vendor's answer on. `noted` is the session and the turn it answers when that
/// turn opened or continued a thread: a stored reply is then where the next turn
/// continues from.
async fn anthropic_response(
    state: &AppState,
    account: &AvailableAccount,
    request: &ResolvedRequest,
    route: RequestRoute,
    answer: Answer,
    tool_reverse: Arc<BTreeMap<String, String>>,
    noted: Option<(String, Turn)>,
) -> Response {
    let model = request.model.as_str();
    let provider = account.provider.clone();
    match answer {
        Answer::Whole(response) => {
            if let Some((session, turn)) = &noted
                && response.status.is_success()
                && let Some(reply) = Stored::of(&response.body)
            {
                state.threads.note_reply(
                    session,
                    &account.token.email,
                    turn,
                    reply,
                    Instant::now(),
                );
            }
            record_json_result(state, provider.clone(), account, &response, model).await;
            json_upstream_response(response, &provider, route, model, &tool_reverse)
        }
        Answer::Stream(mut response) => {
            if let Some((session, turn)) = noted
                && response.status.is_success()
            {
                response.body = note_streamed_reply(
                    response.body,
                    state.threads.clone(),
                    session,
                    account.token.email.clone(),
                    turn,
                );
            }
            let accounting = stream_accounting(
                state,
                provider.clone(),
                account,
                response.status,
                response.retry_hint,
                response.quota.clone(),
                model,
            )
            .await;
            sse_upstream_response(
                response,
                provider,
                route,
                model,
                1,
                accounting,
                tool_reverse,
            )
        }
    }
}

/// What a threaded turn is sent again as when the vendor's answer may be its thread's
/// doing, with what the vendor said, for the operator. Nothing when the answer stands.
///
/// The vendor says why in words that change, so the words decide nothing. The status
/// does, and for a continue the vendor's code for a thread that is gone or busy.
async fn sent_again_as(threading: &Threading, answer: &mut Answer) -> Option<(Threading, String)> {
    let status = answer.status();
    // An expired token and a rate limit are the Account's whatever the request carried,
    // as for any request. Any other 4xx may be the thread's doing.
    let client_error = status.is_client_error() && !matches!(status.as_u16(), 401 | 429);
    // A vendor fault on a continue may be the thread's too: only a continue asks the
    // vendor for what it holds. A 529 is the vendor saying it is overloaded, which another
    // request would only add to. A fault on a create fails over as for any request.
    let vendor_fault = status.is_server_error() && status.as_u16() != 529;
    let the_threads = match threading {
        Threading::Plain => false,
        Threading::Create => client_error,
        Threading::Continue { .. } => client_error || vendor_fault,
    };
    if !the_threads {
        return None;
    }
    let error = answer.error().await;
    let message: String = error
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    // A thread that is gone or busy says nothing against the conversation, which opens
    // another. Anything else the vendor would answer the same way on the next continue,
    // so the conversation goes on plain.
    let gone = [
        "thread_not_found",
        "thread_already_continued",
        "thread_continue_in_flight",
    ];
    let code = error
        .pointer("/error/details/error_code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let again = if matches!(threading, Threading::Continue { .. }) && gone.contains(&code) {
        Threading::Create
    } else {
        Threading::Plain
    };
    Some((again, format!("{} {message}", status.as_u16())))
}

/// A streamed reply, read as it passes so that the turn after it can continue from it.
/// Every chunk goes on unchanged, and the reply is noted before its last chunk does, so
/// the client cannot send the next turn first.
fn note_streamed_reply(
    mut input: UpstreamSseStream,
    threads: Arc<ThreadLedger>,
    session: String,
    account: String,
    turn: Turn,
) -> UpstreamSseStream {
    Box::pin(try_stream! {
        let mut buffer = Vec::new();
        let mut reply = Some(StreamingReply::default());
        while let Some(chunk) = input.next().await {
            let chunk = chunk?;
            let mut over = false;
            if let Some(open) = reply.as_mut() {
                buffer.extend_from_slice(&chunk);
                // A stream this reader cannot follow is passed on all the same, and the
                // turn after it starts a new thread.
                match drain_complete_sse_events(&mut buffer) {
                    Ok(events) => {
                        for (_, data) in events {
                            if let Ok(event) = serde_json::from_str::<Value>(&data) {
                                open.feed(&event);
                            }
                        }
                        over = open.finished();
                    }
                    Err(_) => over = true,
                }
                if over && let Some(stored) = open.stored() {
                    threads.note_reply(&session, &account, &turn, stored, Instant::now());
                }
            }
            if over {
                reply = None;
                buffer = Vec::new();
            }
            yield chunk;
        }
    })
}

async fn stream_accounting(
    state: &AppState,
    provider: ProviderId,
    account: &AvailableAccount,
    status: StatusCode,
    retry_hint: Option<Duration>,
    quota: Option<QuotaSnapshot>,
    model: &str,
) -> Option<StreamAccounting> {
    // The headers arrive with the stream's response, before any body, so they
    // are booked here whatever the status: a 429 stream is still an
    // observation of where the account's windows stand.
    record_provider_quota(state, &provider, account, quota).await;
    if status.is_success() {
        Some(StreamAccounting {
            state: state.clone(),
            provider,
            account: account.clone(),
            model: model.to_string(),
            owed: Arc::new(AtomicBool::new(true)),
        })
    } else {
        record_model_failure(state, account, status, None, retry_hint, Some(model), None).await;
        None
    }
}

async fn record_json_result(
    state: &AppState,
    provider: ProviderId,
    account: &AvailableAccount,
    response: &UpstreamJsonResponse,
    model: &str,
) {
    record_provider_quota(state, &provider, account, response.quota.clone()).await;
    if response.status.is_success() {
        record_provider_success(
            state,
            account,
            usage_from_response(&response.body),
            model,
            None,
        )
        .await;
    } else {
        record_model_failure(
            state,
            account,
            response.status,
            None,
            response.retry_hint,
            Some(model),
            None,
        )
        .await;
    }
}

async fn upstream_failure_response(
    state: &AppState,
    provider: ProviderId,
    account: &AvailableAccount,
    error: &anyhow::Error,
) -> Response {
    record_provider_failure(
        state,
        account,
        StatusCode::BAD_GATEWAY,
        Some(&error_chain(error)),
        None,
    )
    .await;
    upstream_error_response(provider, error)
}

fn require_api_key(
    state: &AppState,
    headers: &HeaderMap,
    apply_rate_limit: bool,
) -> Result<(), AppError> {
    let Some(api_key) = extract_api_key(headers) else {
        return Err(AppError::simple(
            StatusCode::UNAUTHORIZED,
            "missing API key",
        ));
    };
    if !state.config.api_keys.contains(&api_key) {
        return Err(AppError::simple(StatusCode::FORBIDDEN, "invalid API key"));
    }
    if apply_rate_limit {
        enforce_rate_limit(state, headers)?;
    }
    Ok(())
}

fn enforce_rate_limit(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    let key = rate_limit_key(headers);
    let now = Instant::now();
    let mut buckets = state.rate_limit_buckets.lock().map_err(|_| {
        AppError::simple(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rate-limit bucket lock is poisoned",
        )
    })?;
    let bucket = buckets.entry(key).or_insert(RateLimitBucket {
        count: 0,
        reset_at: now + RATE_LIMIT_WINDOW,
    });
    if now > bucket.reset_at {
        bucket.count = 1;
        bucket.reset_at = now + RATE_LIMIT_WINDOW;
        return Ok(());
    }
    bucket.count += 1;
    if bucket.count > RATE_LIMIT_MAX {
        return Err(AppError::simple(
            StatusCode::TOO_MANY_REQUESTS,
            "too many requests",
        ));
    }
    Ok(())
}

fn rate_limit_key(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("unknown")
        .to_string()
}

fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
        })
}

/// Put the configured limit where axum actually reads the body.
///
/// The extractor buffers a request before any handler runs, and it does so under its own
/// default — 2 MiB — which the relay's own check cannot see, because that check runs inside
/// the handler, after the bytes are already in memory. Left unset, a configured `200mb`
/// therefore rejected every body past 2 MiB inside the extractor, with axum's message
/// instead of the relay's.
///
/// Both layers are handed the same number, so neither can apply a limit other than the one
/// the operator configured. Which of them *answers* is decided by ordering rather than by
/// the value: the extractor reads first, so an honest oversized request is refused there,
/// and `enforce_body_limit` sees only what was already read.
fn extractor_body_limit(limit: BodyLimit) -> DefaultBodyLimit {
    match limit {
        // Saturating rather than truncating. A limit above `usize::MAX` is unreachable on the
        // 64-bit targets this ships for; on a 32-bit one it is absurd anyway (4 GiB), and
        // saturating to `usize::MAX` is the most permissive value that target can express,
        // where truncating could wrap to 0 and turn a typo into "no bodies at all".
        BodyLimit::Limited(max) => {
            DefaultBodyLimit::max(usize::try_from(max).unwrap_or(usize::MAX))
        }
        BodyLimit::Unlimited => DefaultBodyLimit::disable(),
    }
}

fn enforce_body_limit(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    let BodyLimit::Limited(limit) = state.body_limit else {
        return Ok(());
    };

    let Some(content_length) = headers.get(CONTENT_LENGTH) else {
        return Err(AppError::simple(
            StatusCode::LENGTH_REQUIRED,
            "missing content-length",
        ));
    };
    let declared_length = content_length
        .to_str()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| AppError::simple(StatusCode::BAD_REQUEST, "invalid content-length"))?;
    if declared_length > limit {
        return Err(AppError::simple(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        ));
    }
    Ok(())
}

/// How much of a conversation's opening the fallback key reads: the first
/// [`AFFINITY_OPENING_MESSAGES`] messages, at most [`AFFINITY_MESSAGE_BYTES`] of each.
///
/// Both bounds are load-bearing, and the per-message one is what makes the window
/// useful at all. pi opens with a developer message far larger than any sane budget,
/// so one aggregate bound fills up inside that shared message and never reaches the
/// first user turn — the one thing that separates two conversations in a project.
/// Every conversation on that model then hashes to the same key, which is the
/// collapse this exists to fix. Budgeting per message leaves room for the turn after
/// the shared opening.
const AFFINITY_OPENING_MESSAGES: usize = 2;
const AFFINITY_MESSAGE_BYTES: usize = 4 * 1024;

/// The conversation a request belongs to, for cache affinity.
///
/// The signals are tried in the order of how directly each names a
/// conversation. A harness that names its session is believed. Then
/// `prompt_cache_key`, the standard `OpenAI` field for exactly this and the
/// only affinity signal a Chat Completions client can send: its body has no
/// top-level `system`, so without it the fallback below could only ever see
/// a model and tool list, which every conversation on that model shares.
///
/// The fallback is a hash of the cacheable prefix: the system blocks and the
/// tool list, which turns of one conversation repeat byte for byte, plus the
/// opening of the message list, which is what separates two conversations on
/// one model and tool set. Deriving the key from the client's credential
/// instead would make every request from one key one conversation, which
/// does not preserve a cache so much as switch Rotation off.
///
/// Only the message window is byte-bounded. `system` and `tools` are serialized
/// whole, as they always have been, so a pathological tool list is hashed in full —
/// measured against a 200 MB body limit, the window costs ~1 ms while a 20 MB `tools`
/// description costs ~2.4 s per call.
///
/// That is left alone deliberately, and the reason is the collision bounding it would
/// buy. The window tolerates truncation because appends land at its end, so its opening
/// is what identifies a conversation; `system` has no such property, and truncating it
/// would let two projects sharing a long system preamble, differing only past the cut,
/// share one affinity entry — the class of bug this key exists to remove. Real harness
/// payloads sit orders of magnitude below the trigger, and the cost needs a valid API
/// key, so the unbounded hash is cheaper than the collision. ADR-0017 records it.
fn conversation_key(headers: &HeaderMap, body: &Value, route: RequestRoute) -> String {
    named_session(headers, body)
        .unwrap_or_else(|| format!("prefix:{}", cacheable_prefix_fingerprint(body, route)))
}

/// The session a harness names for its conversation: a session header, or the
/// `prompt_cache_key` its body carries.
fn named_session(headers: &HeaderMap, body: &Value) -> Option<String> {
    // `header_str` treats a blank value as absent. It did not always: a client sending
    // `x-session-id:` with nothing after it collapsed every one of its conversations
    // onto the single key `""`, so one failover moved all of them — the same
    // blast-radius bug this key exists to fix. (`apply_cloaking` in src/upstream.rs reads
    // the same header for the cloaked session id and still accepts a blank one; that is
    // pre-existing, upstream-facing, and out of this change's scope.)
    // The body field below rejects a blank string for the same reason.
    if let Some(session) = header_str(headers, "x-claude-code-session-id")
        .or_else(|| header_str(headers, "x-session-id"))
    {
        return Some(session.to_string());
    }
    body.get("prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty())
        .map(ToOwned::to_owned)
}

/// Command Code's accepted session headers, in upstream precedence order. Prefer
/// a named session over a body cache key; never use the inferred prefix hash,
/// which can change as the opening turn grows or collide across conversations.
fn commandcode_session(headers: &HeaderMap, body: &Value) -> Option<String> {
    let session = [
        "commandcode-session-id",
        "x-claude-code-session-id",
        "session-id",
        "session_id",
        "x-session-affinity",
        "x-deepseek-harness-session-id",
        "agent-session-id",
        "x-session-id",
    ]
    .into_iter()
    .find_map(|name| header_str(headers, name))
    .or_else(|| {
        ["session_id", "sessionId", "prompt_cache_key"]
            .into_iter()
            .find_map(|name| {
                body.get(name)
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
            })
    })?;
    valid_commandcode_session(session).then(|| session.to_owned())
}

/// The bytes a conversation's prompt cache is keyed on, canonicalized: the system
/// blocks, the tool list, the model, and the opening of the message list.
///
/// This is what [`conversation_key`] hashes when a client names no session, and what the
/// `"cacheable prefix"` log line hashes for every request. One definition, because the two
/// exist to make the same claim about the same bytes: two requests whose values match
/// differ nowhere inside this material.
///
/// It is **not** the whole request. Anything appended after the opening window is outside
/// it by construction — that is what makes it stable across turns of one conversation — so
/// a mismatch in the tail is invisible here. That is the one thing the fingerprint does
/// not see, and it is why it is worth printing: an unchanged fingerprint beside a collapsed
/// cache read rules out every writer this relay and its client control, leaving the
/// upstream's own cache.
fn cacheable_prefix(body: &Value, route: RequestRoute) -> String {
    let mut prefix = json!({
        "system": body.get("system"),
        "tools": body.get("tools"),
        "model": body.get("model"),
    })
    .to_string();
    // Every dialect contributes its opening. Messages has no
    // `prompt_cache_key` on pi's wire and pi-ai hardcodes `x-session-affinity`
    // there, so without this it falls back to hashing only `system`, `tools`
    // and `model` — which every conversation in one project shares, the same
    // collapse that made Chat Completions re-bill (ADR-0017).
    prefix.push_str(&cacheable_opening(body, route));
    prefix
}

/// [`cacheable_prefix`] as one comparison-ready value, for the `"cacheable prefix"` line.
fn cacheable_prefix_fingerprint(body: &Value, route: RequestRoute) -> String {
    sha256_hex(&cacheable_prefix(body, route))
}

/// How many turns the dialect's message list carries, for the `"cacheable prefix"` line.
///
/// The opening window is a fixed slice of this list, so the count is what says whether a
/// repeat fingerprint came from a request that grew (the expected shape) or from one that
/// replaced the tail. Responses keeps its turns in `input`, with `messages` as the
/// fallback the route itself takes.
fn message_count(body: &Value, route: RequestRoute) -> usize {
    let turns = match route {
        RequestRoute::Chat | RequestRoute::Messages => body.get("messages"),
        RequestRoute::Responses => body
            .get("input")
            .filter(|value| !value.is_null())
            .or_else(|| body.get("messages")),
    };
    message_items(turns).count()
}

/// The `"cacheable prefix"` line: one request's cacheable material as a hash, beside the
/// turn count that says how far the list behind it has run.
///
/// One line per client request, and the line a cache miss is read against. An upstream
/// bills the whole prefix when the bytes it cached no longer match, so a fingerprint that
/// repeats while the billed cache read (`"upstream usage"`) collapses puts the writer
/// upstream, and one that changes names the relay or the harness as the writer. The
/// fingerprint covers exactly what [`cacheable_prefix`] covers, and no more.
///
/// Both values are built only while this level is on: `tracing` evaluates field
/// expressions lazily, so `debug: off` pays neither the hash nor the allocation.
fn log_cacheable_prefix(
    provider: &ProviderId,
    route: RequestRoute,
    model: &str,
    conversation: &str,
    body: &Value,
) {
    tracing::debug!(
        provider = %provider,
        route = ?route,
        model = %model,
        conversation = %conversation,
        messages = message_count(body, route),
        prefix = %cacheable_prefix_fingerprint(body, route),
        "cacheable prefix"
    );
}

/// The opening of a request's cacheable content, canonicalized: the first
/// [`AFFINITY_OPENING_MESSAGES`] messages, each cut to [`AFFINITY_MESSAGE_BYTES`], and
/// for Responses the `instructions` that dialect keeps its system prompt in.
///
/// The window is a fixed *count* of leading messages, not a growing slice of the
/// list, and that is the whole design. Appends land at the end, so a window over a
/// fixed prefix keeps the same key turn after turn, while two conversations that
/// differ anywhere inside the window never collide. A window that instead read the
/// list up to a byte budget re-keyed a conversation on every turn until it outgrew
/// the budget, and once it had outgrown it the hash covered only the shared opening.
///
/// Two messages is the smallest window that can satisfy both requirements on a first
/// turn, and no window can satisfy both on a single-message first turn: with only
/// message 0 in hand, "this conversation grows" and "this is a different
/// conversation" are the same observation. A conversation that opens with one message
/// therefore settles on its second turn, and one whose window already holds two never
/// moves — every pi Chat request, which puts its developer or system message first.
/// pi's Messages dialect is the exception that does move once: there the system prompt
/// is a top-level `system` field, not a message, so a first turn fills only one slot.
fn cacheable_opening(body: &Value, route: RequestRoute) -> String {
    let mut out = String::new();
    match route {
        RequestRoute::Chat | RequestRoute::Messages => {
            push_opening(&mut out, body.get("messages"));
        }
        RequestRoute::Responses => {
            push_opening(&mut out, body.get("instructions"));
            // `input` or `messages`, in that order, because that is the order the route
            // itself resolves them: the handler accepts either field and Translation reads
            // `input` with `messages` as the fallback (see `responses_to_anthropic`). Reading
            // only `input` left a `messages`-shaped Responses body with an empty window, so
            // it collapsed onto the model and tool hash — the very bug this key exists to
            // fix, still live on a third route.
            let turns = body
                .get("input")
                .filter(|value| !value.is_null())
                .or_else(|| body.get("messages"));
            push_opening(&mut out, turns);
        }
    }
    out
}

/// The first [`AFFINITY_OPENING_MESSAGES`] entries of one message field, each cut to
/// [`AFFINITY_MESSAGE_BYTES`].
fn push_opening(out: &mut String, value: Option<&Value>) {
    for item in message_items(value).take(AFFINITY_OPENING_MESSAGES) {
        push_prefix(out, &item.to_string(), AFFINITY_MESSAGE_BYTES);
        out.push('\n');
    }
}

/// The entries of a message field, whether the dialect carries them as an
/// array or (Responses) as one bare string.
fn message_items(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.into_iter().flat_map(|value| match value {
        Value::Array(items) => items.iter(),
        single => std::slice::from_ref(single).iter(),
    })
}

/// Append at most `limit` bytes of `text`, never splitting a UTF-8 character.
///
/// The budget is per call, not per buffer: a shared 15 KB system prompt must not be
/// able to spend the whole window and crowd out the turn after it.
fn push_prefix(buffer: &mut String, text: &str, limit: usize) {
    let mut end = text.len().min(limit);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    buffer.push_str(&text[..end]);
}

/// The value of `name`, when the request carries one and it is not blank.
///
/// Blank is treated as absent, which is what lets `conversation_key` fall through from
/// an empty `x-claude-code-session-id` to a real `x-session-id` rather than letting the
/// empty one mask it.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
}

async fn next_provider_account(
    state: &AppState,
    provider: ProviderId,
    conversation: &str,
) -> Result<AvailableAccount, AppError> {
    let Some(pool) = state.account_managers.pool(&provider) else {
        return Err(AppError::provider(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no available {provider} account; run login for {provider}"),
            "no_account_for_provider",
            provider,
        ));
    };
    let result = pool.lock().await.account_for(conversation);
    finish_selection(
        pool,
        provider,
        conversation,
        result,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
}

async fn profiled_codex(
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    route: RequestRoute,
    request: &ResolvedRequest,
    q: &crate::accounts::routing::Route,
) -> Response {
    let mut plan = crate::accounts::routing::Plan::default();
    let mut last = None;
    loop {
        let account = match profiled_account(state, &request.conversation, q, &mut plan).await {
            Ok(a) => a,
            Err(e) if e.error_type == Some("token_refresh_failed") => {
                plan.retry(401);
                last = Some(e.into_response());
                continue;
            }
            Err(e) => return last.unwrap_or_else(|| e.into_response()),
        };
        let mut response =
            route_codex_request(state, headers, body, route, request, &account).await;
        if !plan.retry(response.status().as_u16()) {
            if !is_account_scoped_billing_failure(
                state,
                ProviderId::codex(),
                &account,
                &mut response,
            )
            .await
            {
                return response;
            }
            plan.retry(402);
        }
        last = Some(response);
    }
}

async fn profiled_account(
    state: &AppState,
    conversation: &str,
    q: &crate::accounts::routing::Route,
    plan: &mut crate::accounts::routing::Plan,
) -> Result<AvailableAccount, AppError> {
    loop {
        let mut manager = state.account_managers.codex.lock().await;
        match manager.routed(q, plan) {
            Ok(result) => {
                let status = if result.retry_after_seconds.is_some() {
                    StatusCode::from_u16(
                        state
                            .config
                            .codex_routing
                            .as_ref()
                            .unwrap()
                            .cooldown
                            .status_code,
                    )
                    .unwrap_or(StatusCode::TOO_MANY_REQUESTS)
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                drop(manager);
                return finish_selection(
                    &state.account_managers.codex,
                    ProviderId::codex(),
                    conversation,
                    result,
                    status,
                )
                .await;
            }
            Err(delay) => {
                drop(manager);
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn finish_selection(
    pool: &tokio::sync::Mutex<AccountManager>,
    provider: ProviderId,
    conversation: &str,
    result: crate::accounts::AccountResult,
    unavailable: StatusCode,
) -> Result<AvailableAccount, AppError> {
    let Some(account) = result.account else {
        return Err(AppError::provider(
            unavailable,
            no_account_message(
                &provider,
                result.failure_kind.as_deref(),
                result.retry_after_seconds,
            ),
            "no_account_for_provider",
            provider,
        ));
    };
    let email = account.token.email.clone();
    // Dispatch counts nothing: the call that records this request's
    // outcome is the call that counts it (ADR-0015).
    let account =
        match AccountManager::refreshed_account(pool, &email, RefreshSource::Request).await {
            Ok(Some(account)) => account,
            Ok(None) => {
                // A rejected refresh has already settled the attempt. A removed or
                // disabled account must not be sent using the stale selection.
                return Err(AppError::provider(
                    StatusCode::BAD_GATEWAY,
                    format!("failed to refresh {provider} account; re-run login for {provider}"),
                    "token_refresh_failed",
                    provider,
                ));
            }
            Err(error) => {
                return Err(AppError::provider(
                    StatusCode::BAD_GATEWAY,
                    format!("failed to refresh {provider} account: {error}"),
                    "token_refresh_failed",
                    provider,
                ));
            }
        };
    // One line per Rotation decision, and the only one that says which account a
    // conversation landed on and why. `debug: off` keeps it out of the
    // default log; `RUST_LOG=pengepul=debug` turns it on for exactly this
    // question.
    //
    // `affinity="rotation"` on a retry does not mean the account is unhealthy: it means
    // the previous one earned a cooldown, one second at the base (`FAILURE_BACKOFF` in
    // src/accounts.rs) for a status-driven failure, or ten minutes for a billing one
    // (`BILLING_COOLDOWN_SECONDS`). It also means "no record of this conversation at all",
    // which is every first turn. Reading it as a health signal cost real time.
    tracing::debug!(
        provider = %provider,
        conversation = %conversation,
        account = %email,
        affinity = result.affinity.as_str(),
        "account selected"
    );
    Ok(account)
}

/// Take the cache counts out of the input count, for the dialects that report them
/// inside it.
///
/// An OpenAI-dialect prompt count is the *whole* prompt and the cache counts are slices
/// of it: `OpenAI`'s own guide shows `input_tokens: 15000` beside `cached_tokens: 12000`
/// and `cache_write_tokens: 3000`, and xAI, Groq, `OpenRouter`, Moonshot and Gemini follow
/// the same convention. Anthropic is the other way round — its `input_tokens` is only
/// the tokens after the last cache breakpoint, and the three counters are disjoint.
/// Subtracting here is what makes `input_tokens` mean one thing on every Provider, and
/// it is the only thing that keeps `carried_tokens` from counting a cache read twice
/// (ADR-0023; docs/research/cache-usage-fields-by-provider.md).
///
/// Floored at zero: an upstream that reports more cached tokens than prompt tokens is
/// broken, and a counter is the wrong place to notice, but it must not record a negative
/// input for every later total to inherit. `saturating_sub` alone does not do that — it
/// saturates at `i64::MIN`, not at 0 — so the floor is explicit, which is also what the
/// Codex CLI itself writes: `(input_tokens - cached_input()).max(0)`.
fn separate_cache_from_input(usage: &mut UsageData) {
    let cached = usage
        .cache_read_input_tokens
        .saturating_add(usage.cache_creation_input_tokens);
    usage.input_tokens = usage.input_tokens.saturating_sub(cached).max(0);
}

/// Record one success's outcome and its usage. Normalizing here rather than where a body
/// is parsed is deliberate: this is the one seam every Provider passes through exactly
/// once per request — the JSON path, the streaming path, and every dialect — while the
/// streaming updaters run on every chunk and would subtract again on each one.
///
/// `provider.kind` is also the honest discriminant, because it describes the upstream
/// that produced the body rather than the shape of the body. A Messages request to a
/// configured OpenAI-compatible endpoint is answered with an Anthropic-shaped body for
/// the client, but `usage` was read from the endpoint's own chat body, and it is Generic
/// here.
async fn record_provider_success(
    state: &AppState,
    account: &AvailableAccount,
    usage: Option<UsageData>,
    model: &str,
    stream: Option<&StreamAccounting>,
) {
    let provider = &account.provider;
    let Some(pool) = state.account_managers.pool(provider) else {
        return;
    };
    let usage = usage.map(|mut usage| {
        if provider.kind != ProviderKind::Anthropic {
            separate_cache_from_input(&mut usage);
        }
        usage
    });
    // The billed cache read, per request, in the normalized sense the panels use: `input`
    // excludes the cache read for every Provider (ADR-0023). Read beside the request's own
    // `"cacheable prefix"` line, this is the pair that separates an upstream that dropped
    // its cache from a body that changed. Silent when there is no usage at all —
    // count-tokens, or a 2xx whose usage would not parse — because a line of zeroes would
    // claim a measurement nobody made.
    if let Some(usage) = usage.as_ref() {
        tracing::debug!(
            provider = %provider,
            account = %account.token.email,
            model = %model,
            input = usage.input_tokens,
            cache_read = usage.cache_read_input_tokens,
            cache_write = usage.cache_creation_input_tokens,
            output = usage.output_tokens,
            "upstream usage"
        );
    }
    AccountManager::record_outcome(pool, |manager| {
        manager.apply_success(&account.token.email, usage.as_ref(), model);
        if let Some(stream) = stream {
            stream.settle();
        }
    })
    .await;
}

/// Count a routing refusal against the account Rotation handed it to, without
/// the cooldown a real failure earns.
async fn record_provider_refusal(
    state: &AppState,
    provider: &ProviderId,
    account: &AvailableAccount,
) {
    if let Some(pool) = state.account_managers.pool(provider) {
        AccountManager::record_outcome(pool, |manager| manager.apply_refusal(&account.token.email))
            .await;
    }
}

/// Book a response's quota headers onto the account that served it, on a
/// success and on an error alike. A 429's headers are the whole point: they
/// say how close the account is to its cap at the moment it was rejected.
async fn record_provider_quota(
    state: &AppState,
    provider: &ProviderId,
    account: &AvailableAccount,
    quota: Option<QuotaSnapshot>,
) {
    let Some(quota) = quota else {
        return;
    };
    let Some(pool) = state.account_managers.pool(provider) else {
        return;
    };
    // One line per observation, and the only place the numbers appear in the
    // log. A window that moved is what an operator correlates with a 429.
    tracing::debug!(
        provider = %provider,
        source = %quota.source,
        windows = %quota
            .windows
            .iter()
            .map(|(window, value)| format!("{window}={:.0}%", value.used_pct))
            .collect::<Vec<_>>()
            .join(","),
        "upstream quota"
    );
    pool.lock().await.record_quota(&account.token.email, quota);
}

/// Put an account on the billing cooldown without counting a second
/// outcome: the request that revealed the drained balance was already
/// recorded where it happened.
async fn record_billing_cooldown(
    state: &AppState,
    provider: &ProviderId,
    account: &AvailableAccount,
    detail: &str,
) {
    if let Some(pool) = state.account_managers.pool(provider) {
        AccountManager::record_outcome(pool, |manager| {
            manager.apply_billing_cooldown(&account.token.email, detail);
        })
        .await;
    }
}

/// An upstream error's whole source chain, for the operator-facing `lastError`.
///
/// `to_string()` reports only the outermost message, so every failure of a given shape
/// reads identically: a connect timeout, a connection reset before the response headers,
/// and a socket that closed after 31 s of silence all record the same
/// `server: error sending request for url (...)`, and for a stream body only
/// `server: error decoding response body`. One string for shapes that differ. That
/// collapsed detail was the one undiagnosed event of a two-round investigation, so this
/// is not a formatting preference.
///
/// anyhow's alternate form joins the chain as `outermost: source: source`. The result is
/// still the `<kind>: <detail>` shape that `record_failure` composes; only the detail
/// grows, and `GET /admin/accounts` is where an operator reads it.
fn error_chain(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

async fn record_model_failure(
    state: &AppState,
    account: &AvailableAccount,
    status: StatusCode,
    detail: Option<&str>,
    hint: Option<Duration>,
    model: Option<&str>,
    stream: Option<&StreamAccounting>,
) {
    let provider = &account.provider;
    let Some(pool) = state.account_managers.pool(provider) else {
        return;
    };
    let email = &account.token.email;
    let hint = hint.filter(|_| matches!(status.as_u16(), 429 | 503));
    AccountManager::record_outcome(pool, |manager| {
        if let Some(model) = model
            && provider.kind == ProviderKind::Codex
            && state.config.codex_routing.is_some()
            && matches!(status.as_u16(), 401..=403 | 408 | 429 | 500..=599)
        {
            let kind = if status == StatusCode::PAYMENT_REQUIRED {
                "billing"
            } else {
                classify_status(status)
            };
            manager.codex_model_failure(email, model, kind, hint);
        } else if matches!(status.as_u16(), 400 | 402 | 404) {
            // Billing may add a cooldown later, but it must not count a second outcome.
            manager.apply_refusal(email);
        } else {
            manager.apply_failure(email, classify_status(status), detail, hint);
        }
        if let Some(stream) = stream {
            stream.settle();
        }
    })
    .await;
}

async fn record_provider_failure(
    state: &AppState,
    account: &AvailableAccount,
    status: StatusCode,
    detail: Option<&str>,
    retry_hint: Option<Duration>,
) {
    record_model_failure(state, account, status, detail, retry_hint, None, None).await;
}

fn no_account_message(
    provider: &ProviderId,
    failure_kind: Option<&str>,
    retry_after_seconds: Option<f64>,
) -> String {
    let mut message = format!("no available {provider} account; run login for {provider}");
    if let Some(failure_kind) = failure_kind {
        write!(message, "; last failure: {failure_kind}").expect("write to String cannot fail");
    }
    if let Some(retry_after_seconds) = retry_after_seconds {
        write!(
            message,
            "; retry after {} seconds",
            retry_after_seconds.ceil()
        )
        .expect("write to String cannot fail");
    }
    message
}

fn classify_status(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "auth",
        403 => "forbidden",
        429 => "rate_limit",
        500..=599 => "server",
        _ => "network",
    }
}

/// Extract token usage from a provider response, accepting both schema families:
/// Anthropic-native (`input_tokens`, `cache_read_input_tokens`, …) and OpenAI-style
/// The four detail objects the dialects differ by, and nothing else: the input counts live
/// in `input_tokens_details` (Responses) or `prompt_tokens_details` (chat), and the output
/// breakdown in `output_tokens_details` (Responses) or `completion_tokens_details` (chat).
const DETAILS_OBJECTS: [&str; 4] = [
    "input_tokens_details",
    "prompt_tokens_details",
    "output_tokens_details",
    "completion_tokens_details",
];

/// The value of `key` in whichever details object carries it.
fn details_field<'a>(usage: &'a Value, key: &str) -> Option<&'a Value> {
    DETAILS_OBJECTS
        .iter()
        .find_map(|details| usage.get(*details).and_then(|details| details.get(key)))
}

/// The tokens the model spent on reasoning, wherever the body reports them: OpenAI-style
/// `reasoning_tokens`, or `thinking_tokens` from Anthropic's thinking-token-count beta.
fn reasoning_from(usage: &Value) -> Option<i64> {
    details_field(usage, "reasoning_tokens")
        .or_else(|| details_field(usage, "thinking_tokens"))
        .or_else(|| usage.get("reasoning_tokens"))
        .and_then(Value::as_i64)
}

/// The output count a body reports, normalized to mean every token the model generated.
///
/// Anthropic and `OpenAI` already report it that way — the Anthropic SDK calls
/// `output_tokens` "the inclusive, authoritative total used for billing", and `OpenAI`'s
/// `reasoning_tokens` is a breakdown of `completion_tokens`. xAI's *chat* dialect is not:
/// its own example is `prompt_tokens: 32, completion_tokens: 9, reasoning_tokens: 110,
/// total_tokens: 151`, which is reasoning outside the completion count and inside the
/// total, and Gemini's `thoughtsTokenCount` beside `candidatesTokenCount` reads the same.
///
/// The vendor's own arithmetic is the discriminant rather than a table of dialects, which
/// is what makes both of xAI's wires come out right: its Responses dialect reports
/// reasoning *inside* `output_tokens` (`131 + 624 = 755`, `reasoning_tokens: 246`), and
/// that total does not match `input + output + reasoning`, so nothing is folded. Where a
/// body reports no `total_tokens` the count is left alone, because guessing would hide the
/// gap that docs/research/cache-usage-fields-by-provider.md records.
fn output_from(usage: &Value) -> Option<i64> {
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_i64);
    let input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_i64);
    let reasoning = reasoning_from(usage).unwrap_or(0);
    let total = usage.get("total_tokens").and_then(Value::as_i64);
    match (output, input, total) {
        (Some(output), Some(input), Some(total))
            if reasoning > 0 && total == input + output + reasoning =>
        {
            Some(output + reasoning)
        }
        (Some(output), _, _) => Some(output),
        _ => None,
    }
}

/// The cache read a body reports, under whichever name its vendor uses:
/// `cache_read_input_tokens` (Anthropic), `cached_tokens` nested in a details object
/// (`OpenAI`, Codex, xAI, Groq, `OpenRouter`), a **flat** `cached_tokens` (Moonshot/Kimi,
/// whose schema has no details object at all), or `prompt_cache_hit_tokens` (`DeepSeek`,
/// which publishes no `cached_tokens` anywhere). Every name and the semantics behind it
/// are in docs/research/cache-usage-fields-by-provider.md; a vendor added there belongs
/// here too, or its cache reads are recorded as zero.
fn cache_read_from(usage: &Value) -> Option<i64> {
    usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_i64)
        .or_else(|| details_field(usage, "cached_tokens").and_then(Value::as_i64))
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_i64))
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_i64))
}

/// The cache write a body reports: Anthropic's flat `cache_creation_input_tokens`, or
/// `cache_write_tokens` nested in a details object, which is where every other vendor that
/// publishes one puts it.
fn cache_write_from(usage: &Value) -> Option<i64> {
    usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_i64)
        .or_else(|| details_field(usage, "cache_write_tokens").and_then(Value::as_i64))
}

/// (`prompt_tokens`/`completion_tokens` with `prompt_tokens_details`/`completion_tokens_details`).
fn usage_from_response(body: &Value) -> Option<UsageData> {
    let usage = body.get("usage")?;
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output_tokens = output_from(usage).unwrap_or_else(|| {
        usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });
    Some(UsageData {
        input_tokens,
        output_tokens,
        cache_creation_input_tokens: cache_write_from(usage).unwrap_or(0),
        cache_creation_1h_input_tokens: UsageData::long_cache_write(usage),
        cache_read_input_tokens: cache_read_from(usage).unwrap_or(0),
        reasoning_output_tokens: reasoning_from(usage).unwrap_or(0),
    })
}

fn upstream_error_response(provider: ProviderId, error: &anyhow::Error) -> Response {
    AppError::provider(
        StatusCode::BAD_GATEWAY,
        format!("upstream request failed: {error}"),
        "network_error",
        provider,
    )
    .into_response()
}

fn json_upstream_response(
    response: UpstreamJsonResponse,
    provider: &ProviderId,
    route: RequestRoute,
    model: &str,
    tool_reverse: &BTreeMap<String, String>,
) -> Response {
    if !response.status.is_success() {
        return (response.status, Json(response.body)).into_response();
    }
    // The sanitizer renamed tool names on the request, so the upstream's reply
    // carries the masked ones too. Restore them while the body is still in the
    // Messages dialect: translation moves each name into the client's shape
    // (`tool_calls[].function.name` in Chat), where the restore cannot read it.
    let mut body = response.body;
    if provider.kind == ProviderKind::Anthropic {
        restore_tool_use_names(&mut body, tool_reverse);
    }
    let body = Translation::between(provider.kind, route).response(body, model);
    (response.status, Json(body)).into_response()
}

fn sse_upstream_response(
    response: UpstreamSseResponse,
    provider: ProviderId,
    route: RequestRoute,
    model: &str,
    expected_choices: u64,
    accounting: Option<StreamAccounting>,
    tool_reverse: Arc<BTreeMap<String, String>>,
) -> Response {
    let body = if response.status.is_success() {
        transformed_sse_stream(
            response.body,
            provider.clone(),
            route,
            model.to_string(),
            expected_choices,
            accounting,
            tool_reverse,
        )
    } else {
        response.body
    };
    Response::builder()
        .status(response.status)
        .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .body(Body::from_stream(body))
        .unwrap_or_else(|error| {
            AppError::provider(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to build stream response: {error}"),
                "internal_error",
                provider,
            )
            .into_response()
        })
}

async fn observe_codex_quota(accounting: Option<&StreamAccounting>, event: &str, raw: &str) {
    let Some(a) = accounting else {
        return;
    };
    if a.provider.kind != ProviderKind::Codex
        || !(event == "codex.rate_limits"
            || (event == "message" && raw.contains("codex.rate_limits")))
    {
        return;
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let quota = quota::codex_event(event, &data, &now_iso());
    record_provider_quota(&a.state, &a.provider, &a.account, quota).await;
}

/// Everything one SSE translation carries from event to event: the
/// per-dialect stream states, the usage it accumulates, and the refusal
/// bookkeeping. One value rather than eight locals, so the streaming loop
/// and the drain that follows it agree on what a stream in progress is.
struct SseStreamStates {
    chat: ChatStreamState,
    responses: ResponsesStreamState,
    anthropic: AnthropicStreamState,
    antigravity: AntigravityChunkState,
    usage: crate::types::UsageData,
    expected_choices: u64,
    finished_choices: BTreeSet<u64>,
    completed: bool,
    /// The message of an in-band error frame the upstream sent, which ends the
    /// stream as a failure.
    stream_error: Option<String>,
    refusal_next_index: u64,
    refusal_open_index: Option<u64>,
}

impl SseStreamStates {
    fn new(model: &str, expected_choices: u64) -> Self {
        Self {
            chat: ChatStreamState::new(model),
            responses: ResponsesStreamState::new(model),
            anthropic: AnthropicStreamState::new(model),
            antigravity: AntigravityChunkState::new(model),
            usage: crate::types::UsageData::default(),
            expected_choices,
            finished_choices: BTreeSet::new(),
            completed: false,
            stream_error: None,
            refusal_next_index: 0,
            refusal_open_index: None,
        }
    }
}

/// One upstream event as the events the client should read: its usage
/// counted, then either the refusal replacement or the dialect transform.
/// The streaming loop and the drain after it both come through here, which
/// is what stops the two from drifting apart.
fn translated_sse_event(
    states: &mut SseStreamStates,
    provider: &ProviderId,
    route: RequestRoute,
    model: &str,
    event: &str,
    raw: &str,
    tool_reverse: &BTreeMap<String, String>,
) -> Vec<String> {
    if states.stream_error.is_some() {
        return Vec::new();
    }
    if let Err(data) = update_stream_usage(provider, event, raw, states) {
        let error = data.get("error").filter(|e| !e.is_null()).unwrap_or(&data);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), ToString::to_string);
        let chunks = if route == RequestRoute::Chat && provider.kind != ProviderKind::Antigravity {
            vec![sse(&data, passthrough_event(event))]
        } else {
            stream_error_event(error, &message, route)
        };
        states.stream_error = Some(message);
        return chunks;
    }
    forward_refusal_event(
        provider,
        route,
        event,
        raw,
        &mut states.refusal_next_index,
        &mut states.refusal_open_index,
    )
    .unwrap_or_else(|| {
        transform_sse_event(
            provider,
            route,
            model,
            &mut states.chat,
            &mut states.responses,
            &mut states.anthropic,
            &mut states.antigravity,
            event,
            raw,
            tool_reverse,
        )
    })
}

fn transformed_sse_stream(
    mut input: UpstreamSseStream,
    provider: ProviderId,
    route: RequestRoute,
    model: String,
    expected_choices: u64,
    accounting: Option<StreamAccounting>,
    tool_reverse: Arc<BTreeMap<String, String>>,
) -> UpstreamSseStream {
    Box::pin(try_stream! {
        let mut buffer = Vec::new();
        let mut states = SseStreamStates::new(&model, expected_choices);

        while let Some(chunk) = input.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    record_stream_failure(accounting.as_ref(), &error_chain(&error)).await;
                    Err(error)?;
                    unreachable!();
                }
            };
            buffer.extend_from_slice(&chunk);
            let events = match drain_complete_sse_events(&mut buffer) {
                Ok(events) => events,
                Err(error) => {
                    record_stream_failure(accounting.as_ref(), &error_chain(&error)).await;
                    Err(error)?;
                    unreachable!();
                }
            };
            for (event, raw) in events {
                observe_codex_quota(accounting.as_ref(), &event, &raw).await;
                for chunk in translated_sse_event(
                    &mut states,
                    &provider,
                    route,
                    &model,
                    &event,
                    &raw,
                    &tool_reverse,
                ) {
                    yield Bytes::from(chunk);
                }
            }
        }
        let events = match finish_sse_events(&mut buffer) {
            Ok(events) => events,
            Err(error) => {
                record_stream_failure(accounting.as_ref(), &error_chain(&error)).await;
                Err(error)?;
                unreachable!();
            }
        };
        for (event, raw) in events {
            observe_codex_quota(accounting.as_ref(), &event, &raw).await;
            for chunk in translated_sse_event(
                &mut states,
                &provider,
                route,
                &model,
                &event,
                &raw,
                &tool_reverse,
            ) {
                yield Bytes::from(chunk);
            }
        }
        // The Messages message a chat-shaped stream became is closed here and
        // nowhere else, because usage often arrives after finish_reason. A
        // stream that already sent an error event gets nothing more.
        if Translation::between(provider.kind, route).closes_its_own_stream()
            && states.stream_error.is_none()
        {
            // A reply the upstream finished — a `finish_reason`, or `[DONE]`
            // alone — closes as a turn; one it cut ends in an error event, as a
            // cut Chat stream ends without `[DONE]`.
            let tail = if states.completed {
                finish_chat_stream(&mut states.anthropic)
            } else {
                cut_chat_stream(&mut states.anthropic)
            };
            for chunk in tail {
                yield Bytes::from(chunk);
            }
        }
        if route == RequestRoute::Responses
            && matches!(provider.kind, ProviderKind::Grok | ProviderKind::Antigravity)
            && states.completed && states.stream_error.is_none()
        {
            for chunk in finish_chat_response(&mut states.responses, &model) {
                yield Bytes::from(chunk);
            }
        }
        // Gemini streams end at `finishReason` with no `[DONE]`; a Chat client
        // waits for the terminator, so it is written here, and only when the
        // upstream finished the reply: a cut stream must not read as complete.
        if provider.kind == ProviderKind::Antigravity
            && route == RequestRoute::Chat
            && states.completed
            && states.stream_error.is_none()
        {
            yield Bytes::from("data: [DONE]\n\n");
        }
        match &states.stream_error {
            Some(message) => record_stream_failure(accounting.as_ref(), message).await,
            None if states.completed => {
                record_stream_success(accounting.as_ref(), &states.usage).await;
            }
            None => {
                record_stream_failure(accounting.as_ref(), "stream terminated before completion")
                    .await;
            }
        }
    })
}

async fn record_stream_success(accounting: Option<&StreamAccounting>, usage: &UsageData) {
    if let Some(accounting) = accounting {
        record_provider_success(
            &accounting.state,
            &accounting.account,
            Some(usage.clone()),
            &accounting.model,
            Some(accounting),
        )
        .await;
    }
}

async fn record_stream_failure(accounting: Option<&StreamAccounting>, detail: &str) {
    if let Some(accounting) = accounting {
        record_model_failure(
            &accounting.state,
            &accounting.account,
            StatusCode::BAD_GATEWAY,
            Some(detail),
            None,
            Some(&accounting.model),
            Some(accounting),
        )
        .await;
    }
}

fn update_stream_usage(
    provider: &ProviderId,
    event: &str,
    raw: &str,
    states: &mut SseStreamStates,
) -> Result<(), Value> {
    let usage = &mut states.usage;
    let completed = &mut states.completed;
    let chat_upstream = matches!(
        provider.kind,
        ProviderKind::Generic | ProviderKind::Grok | ProviderKind::Antigravity
    );
    if chat_upstream && event == "error" {
        return Err(serde_json::from_str(raw).unwrap_or_else(|_| json!({"message": raw})));
    }
    if raw == "[DONE]" {
        *completed = true;
        return Ok(());
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Ok(());
    };
    if chat_upstream && !data["error"].is_null() {
        return Err(data);
    }
    match provider.kind {
        ProviderKind::Anthropic => update_anthropic_stream_usage(event, &data, usage, completed),
        ProviderKind::Codex => update_codex_stream_usage(event, &data, usage, completed),
        // Grok rides the generic path: it streams Chat Completions chunks,
        // and servers that opt into usage carry it on a late chunk (often
        // the last before [DONE]) in the same shape as the streamed body.
        ProviderKind::Grok | ProviderKind::Generic => {
            for choice in data["choices"].as_array().into_iter().flatten() {
                if choice["finish_reason"].as_str().is_none_or(str::is_empty) {
                    continue;
                }
                if states.expected_choices == 1 {
                    *completed = true;
                } else if let Some(index) = choice["index"]
                    .as_u64()
                    .filter(|i| *i < states.expected_choices)
                {
                    states.finished_choices.insert(index);
                    *completed |=
                        u64::try_from(states.finished_choices.len()) == Ok(states.expected_choices);
                }
            }
            update_generic_stream_usage(&data, usage);
        }
        ProviderKind::Antigravity => update_antigravity_stream_usage(&data, usage, completed),
    }
    Ok(())
}

fn update_antigravity_stream_usage(data: &Value, usage: &mut UsageData, completed: &mut bool) {
    // Every SSE line is the envelope: `{"response": {<gemini chunk>}}`.
    let gemini = data.get("response").unwrap_or(data);
    if let Some(next) = gemini_usage(gemini.get("usageMetadata")) {
        usage.input_tokens = int_field_or(&next, "prompt_tokens", usage.input_tokens);
        usage.output_tokens = output_from(&next).unwrap_or(usage.output_tokens);
        usage.cache_read_input_tokens =
            cache_read_from(&next).unwrap_or(usage.cache_read_input_tokens);
        usage.reasoning_output_tokens =
            reasoning_from(&next).unwrap_or(usage.reasoning_output_tokens);
    }
    // Gemini closes a stream with a `finishReason` and no `[DONE]`, so this is
    // the one place a streamed reply is known to be complete.
    if crate::translate::gemini_turn_ended(gemini) {
        *completed = true;
    }
}

fn update_generic_stream_usage(data: &Value, usage: &mut UsageData) {
    let Some(next) = data.get("usage") else {
        return;
    };
    // Chunks without usage (or with null fields) must not clobber what
    // earlier chunks recorded.
    usage.input_tokens = int_field_or(next, "prompt_tokens", usage.input_tokens);
    usage.output_tokens = output_from(next).unwrap_or(usage.output_tokens);
    usage.cache_read_input_tokens = cache_read_from(next).unwrap_or(usage.cache_read_input_tokens);
    usage.cache_creation_input_tokens =
        cache_write_from(next).unwrap_or(usage.cache_creation_input_tokens);
    usage.reasoning_output_tokens = reasoning_from(next).unwrap_or(usage.reasoning_output_tokens);
}

fn update_anthropic_stream_usage(
    event: &str,
    data: &Value,
    usage: &mut UsageData,
    completed: &mut bool,
) {
    match event {
        "message_start" => {
            if let Some(payload) = data.get("message").and_then(|message| message.get("usage")) {
                usage.input_tokens = int_field_or(payload, "input_tokens", usage.input_tokens);
                usage.cache_creation_input_tokens = int_field_or(
                    payload,
                    "cache_creation_input_tokens",
                    usage.cache_creation_input_tokens,
                );
                usage.cache_creation_1h_input_tokens = UsageData::long_cache_write(payload);
                usage.cache_read_input_tokens = int_field_or(
                    payload,
                    "cache_read_input_tokens",
                    usage.cache_read_input_tokens,
                );
            }
        }
        "message_delta" => {
            if let Some(payload) = data.get("usage") {
                usage.output_tokens = int_field_or(payload, "output_tokens", usage.output_tokens);
                usage.reasoning_output_tokens = payload
                    .get("output_tokens_details")
                    .and_then(|details| details.get("thinking_tokens"))
                    .and_then(Value::as_i64)
                    .unwrap_or(usage.reasoning_output_tokens);
            }
        }
        "message_stop" => *completed = true,
        _ => {}
    }
}

fn update_codex_stream_usage(
    event: &str,
    data: &Value,
    usage: &mut UsageData,
    completed: &mut bool,
) {
    if matches!(event, "response.completed" | "response.incomplete") {
        *completed = true;
        let response = data.get("response").unwrap_or(data);
        if let Some(next_usage) = usage_from_response(response) {
            *usage = next_usage;
        }
    }
}

fn int_field_or(value: &Value, key: &str, default: i64) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(default)
}

/// Turn an Anthropic streaming refusal into a deliverable assistant text message.
///
/// A refusal arrives as a `message_delta` with `delta.stop_reason == "refusal"` and
/// no content, which openclaw surfaces to the user only as a generic "LLM request
/// failed". To make the reason visible in the chat, inject a text block carrying it
/// and rewrite the stop reason to `end_turn` so the turn reads as a normal
/// completion. `next_index`/`open_index` track the content-block cursor so the
/// injected block lands on a free index (and any open block is closed first).
/// Returns the replacement SSE chunks for a refusal event, or `None` to fall
/// through to the normal transform.
fn forward_refusal_event(
    provider: &ProviderId,
    route: RequestRoute,
    event: &str,
    raw: &str,
    next_index: &mut u64,
    open_index: &mut Option<u64>,
) -> Option<Vec<String>> {
    if provider.kind != ProviderKind::Anthropic || !matches!(route, RequestRoute::Messages) {
        return None;
    }
    let data = serde_json::from_str::<Value>(raw).ok()?;
    match event {
        "content_block_start" => {
            if let Some(i) = data.get("index").and_then(Value::as_u64) {
                *next_index = i + 1;
                *open_index = Some(i);
            }
            None
        }
        "content_block_stop" => {
            *open_index = None;
            None
        }
        "message_delta"
            if data.pointer("/delta/stop_reason").and_then(Value::as_str) == Some("refusal") =>
        {
            let category = data
                .pointer("/delta/stop_details/category")
                .and_then(Value::as_str)
                .unwrap_or("unspecified");
            let reason = format!(
                "⚠️ Upstream refusal: Anthropic declined to generate a response (safety category: {category})."
            );
            let mut out = Vec::new();
            if let Some(open) = open_index.take() {
                out.push(sse(
                    &serde_json::json!({"type": "content_block_stop", "index": open}),
                    Some("content_block_stop"),
                ));
            }
            let idx = *next_index;
            out.push(sse(
                &serde_json::json!({
                    "type": "content_block_start", "index": idx,
                    "content_block": {"type": "text", "text": ""}
                }),
                Some("content_block_start"),
            ));
            out.push(sse(
                &serde_json::json!({
                    "type": "content_block_delta", "index": idx,
                    "delta": {"type": "text_delta", "text": reason}
                }),
                Some("content_block_delta"),
            ));
            out.push(sse(
                &serde_json::json!({"type": "content_block_stop", "index": idx}),
                Some("content_block_stop"),
            ));
            let mut fixed = data;
            fixed["delta"]["stop_reason"] = Value::String("end_turn".to_string());
            fixed["delta"]["stop_details"] = Value::Null;
            out.push(sse(&fixed, Some("message_delta")));
            Some(out)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn transform_sse_event(
    provider: &ProviderId,
    route: RequestRoute,
    model: &str,
    chat_state: &mut ChatStreamState,
    responses_state: &mut ResponsesStreamState,
    anthropic_state: &mut AnthropicStreamState,
    antigravity_state: &mut AntigravityChunkState,
    event: &str,
    raw: &str,
    tool_reverse: &BTreeMap<String, String>,
) -> Vec<String> {
    if raw == "[DONE]" {
        return match (provider.kind, route) {
            (ProviderKind::Anthropic, RequestRoute::Messages)
            | (ProviderKind::Codex, RequestRoute::Responses) => {
                vec!["data: [DONE]\n\n".to_string()]
            }
            // Responses gets one terminal event after all usage and errors.
            (ProviderKind::Grok | ProviderKind::Antigravity, RequestRoute::Responses) => Vec::new(),
            // Chat Completions clients — generic upstreams included — end
            // their stream with [DONE]; dropping it hangs parsers that wait
            // for the terminator.
            _ => vec!["data: [DONE]\n\n".to_string()],
        };
    }

    let parsed = serde_json::from_str::<Value>(raw);
    match (provider.kind, route) {
        (ProviderKind::Anthropic, RequestRoute::Messages)
        | (ProviderKind::Codex, RequestRoute::Responses) => parsed.map_or_else(
            |_| {
                vec![sse(
                    &Value::String(raw.to_string()),
                    passthrough_event(event),
                )]
            },
            |mut data| {
                restore_tool_use_names(&mut data, tool_reverse);
                vec![sse(&data, passthrough_event(event))]
            },
        ),
        // Masked names are restored before the conversion: it moves each one into
        // the client's shape, where `restore_tool_use_names` cannot find it.
        (ProviderKind::Anthropic, RequestRoute::Chat) => parsed.map_or_else(
            |_| Vec::new(),
            |mut data| {
                restore_tool_use_names(&mut data, tool_reverse);
                anthropic_sse_to_chat(event, &data, chat_state)
            },
        ),
        (ProviderKind::Anthropic, RequestRoute::Responses) => parsed.map_or_else(
            |_| Vec::new(),
            |mut data| {
                restore_tool_use_names(&mut data, tool_reverse);
                anthropic_sse_to_responses(event, &data, responses_state, model)
            },
        ),
        (ProviderKind::Codex, RequestRoute::Chat) => parsed.map_or_else(
            |_| Vec::new(),
            |data| responses_sse_to_chat(event, &data, chat_state),
        ),
        (ProviderKind::Codex, RequestRoute::Messages) => parsed.map_or_else(
            |_| Vec::new(),
            |data| responses_sse_to_anthropic(event, &data, anthropic_state),
        ),
        (ProviderKind::Grok, RequestRoute::Responses) => parsed.map_or_else(
            |_| Vec::new(),
            |data| chat_response_delta(&data, responses_state, model),
        ),
        // A generic endpoint answers in Chat Completions, so a Chat client
        // reads its stream unchanged. Grok streams the same dialect; its
        // reasoning_content deltas ride along untouched.
        (ProviderKind::Grok | ProviderKind::Generic, RequestRoute::Chat) => parsed.map_or_else(
            |_| Vec::new(),
            |data| vec![sse(&data, passthrough_event(event))],
        ),
        (ProviderKind::Grok | ProviderKind::Generic, RequestRoute::Messages) => parsed.map_or_else(
            |_| Vec::new(),
            |data| chat_sse_to_anthropic(&data, anthropic_state),
        ),
        // Antigravity streams Gemini chunks. Each one becomes a Chat chunk
        // first, then the client's dialect, so the same converters serve it as
        // serve grok and a configured endpoint.
        (ProviderKind::Antigravity, _) => parsed.map_or_else(
            |_| Vec::new(),
            |data| {
                let gemini = data.get("response").cloned().unwrap_or(data);
                antigravity_state
                    .chunk(&gemini)
                    .map_or_else(Vec::new, |mut chunk| match route {
                        RequestRoute::Chat => {
                            // Gemini repeats its cumulative usage on every chunk;
                            // a Chat client is told once, on the final one. The
                            // relay's own count reads the raw frames.
                            if chunk["choices"][0]["finish_reason"].is_null()
                                && let Some(object) = chunk.as_object_mut()
                            {
                                object.remove("usage");
                            }
                            vec![sse(&chunk, None)]
                        }
                        RequestRoute::Messages => chat_sse_to_anthropic(&chunk, anthropic_state),
                        RequestRoute::Responses => {
                            chat_response_delta(&chunk, responses_state, model)
                        }
                    })
            },
        ),
        (ProviderKind::Generic, _) => parsed.map_or_else(
            |_| Vec::new(),
            |data| vec![sse(&data, passthrough_event(event))],
        ),
    }
}

/// An in-band upstream error in the client's dialect: a data frame carrying
/// `error` for Chat, and the `error` event Messages and Responses define.
fn stream_error_event(error: &Value, message: &str, route: RequestRoute) -> Vec<String> {
    let code = error.get("status").cloned().unwrap_or(Value::Null);
    match route {
        RequestRoute::Chat => vec![sse(
            &json!({"error": {"message": message, "type": "upstream_error", "code": code}}),
            None,
        )],
        RequestRoute::Messages => vec![sse(
            &json!({"type": "error", "error": {"type": "api_error", "message": message}}),
            Some("error"),
        )],
        RequestRoute::Responses => vec![sse(
            &json!({"type": "error", "code": code, "message": message, "param": Value::Null}),
            Some("error"),
        )],
    }
}

fn passthrough_event(event: &str) -> Option<&str> {
    (event != "message").then_some(event)
}

fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(key, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (key.as_str().to_ascii_lowercase(), value.to_string()))
        })
        .collect()
}

fn body_with_model(body: &Value, model: &str) -> Value {
    let mut next_body = body.clone();
    if let Some(object) = next_body.as_object_mut() {
        object.insert("model".to_string(), Value::String(model.to_string()));
    }
    next_body
}

/// What one (Inbound dialect, Provider) pair does to the request body, the whole
/// response and the stream's close.
///
/// Those three stages ask this instead of each matching on the pair, so a new
/// pair is one more arm here and the compiler carries it to all three. Each
/// stream event is the exception: `transform_sse_event` translates it under its
/// own match over the same pair, so a new pair is stated there too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Translation {
    /// The dialect the provider speaks: nothing to translate.
    Native,
    ChatToAnthropic,
    ResponsesToAnthropic,
    AnthropicToChat,
    AnthropicToResponses,
    ChatToResponses,
    ResponsesToChat,
}

impl Translation {
    /// The pair, resolved once. A pair the relay refuses never reaches
    /// here: routing answers it 501 before an account is chosen.
    const fn between(provider: ProviderKind, route: RequestRoute) -> Self {
        match (provider, route) {
            (ProviderKind::Anthropic, RequestRoute::Chat) => Self::ChatToAnthropic,
            (ProviderKind::Anthropic, RequestRoute::Responses) => Self::ResponsesToAnthropic,
            (ProviderKind::Codex, RequestRoute::Chat) => Self::ChatToResponses,
            (ProviderKind::Codex, RequestRoute::Messages) => Self::AnthropicToResponses,
            // Grok rides the generic chat translation for Messages and adds
            // a Responses converter of its own. Antigravity's route takes the
            // client's dialect to Chat before the Gemini envelope, so it rides
            // the same pair.
            (
                ProviderKind::Grok | ProviderKind::Antigravity | ProviderKind::Generic,
                RequestRoute::Messages,
            ) => Self::AnthropicToChat,
            (ProviderKind::Grok | ProviderKind::Antigravity, RequestRoute::Responses) => {
                Self::ResponsesToChat
            }
            // The pairs where the client already speaks the upstream's
            // dialect, plus (Generic, Responses), which routing answers 501
            // before an account is chosen. The arms are here so the match is
            // total, not because each is reachable.
            (ProviderKind::Anthropic, RequestRoute::Messages)
            | (ProviderKind::Codex, RequestRoute::Responses)
            | (ProviderKind::Grok | ProviderKind::Antigravity, RequestRoute::Chat)
            | (ProviderKind::Generic, RequestRoute::Chat | RequestRoute::Responses) => Self::Native,
        }
    }

    /// The client's body in the dialect the upstream speaks.
    fn request(self, body: &Value) -> Value {
        match self {
            Self::Native => body.clone(),
            Self::ChatToAnthropic => openai_to_anthropic(body),
            Self::ResponsesToAnthropic => responses_to_anthropic(body),
            Self::AnthropicToChat => anthropic_to_chat_request(body),
            Self::AnthropicToResponses => anthropic_to_responses_request(body),
            Self::ChatToResponses => chat_to_responses_request(body),
            Self::ResponsesToChat => responses_to_chat_request(body),
        }
    }

    /// The upstream's whole reply in the dialect the client asked in.
    /// Each name says which way the request went, so the reply is its
    /// inverse: a Chat request served by anthropic comes back as Messages
    /// and has to leave as Chat.
    fn response(self, body: Value, model: &str) -> Value {
        match self {
            Self::Native => body,
            Self::ChatToAnthropic => anthropic_to_openai(&body, model),
            Self::ResponsesToAnthropic => anthropic_to_responses(&body, model),
            Self::AnthropicToChat => chat_to_anthropic_message(&body, model),
            Self::AnthropicToResponses => responses_to_anthropic_message(&body, model),
            Self::ChatToResponses => responses_to_chat_completion(&body, model),
            Self::ResponsesToChat => chat_to_responses_message(&body, model),
        }
    }

    /// Whether the stream this pair produces owes a closing act after the
    /// last event. Only the Messages-from-Chat arm does: that dialect names
    /// no event that closes a message.
    const fn closes_its_own_stream(self) -> bool {
        matches!(self, Self::AnthropicToChat)
    }
}

// GPT-6.2 and later place top-level instructions after the growing input.
// Match the native clients by keeping Chat's instructions in the stable prefix.
fn codex_developer_prefix(model: &str) -> bool {
    let Some(version) = model.strip_prefix("gpt-") else {
        return false;
    };
    let mut parts = version.split(['.', '-']);
    match parts.next().and_then(|s| s.parse::<u32>().ok()) {
        Some(6) => {
            version.starts_with("6.")
                && parts
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some_and(|v| v >= 2)
        }
        Some(major) => major > 6,
        None => false,
    }
}

/// The body an upstream is handed: the client's, in the dialect that
/// upstream speaks, carrying the resolved model id.
fn upstream_request_body(
    provider: ProviderKind,
    route: RequestRoute,
    body: &Value,
    model: &str,
) -> Value {
    let translated = Translation::between(provider, route).request(body);
    let body = body_with_model(&translated, model);
    if provider != ProviderKind::Codex {
        return body;
    }
    // Translated requests can contain limits the Codex backend rejects.
    let mut normalized = normalize_codex_responses_body(&body);
    if let Some(object) = normalized.as_object_mut() {
        object.insert("stream".to_string(), Value::Bool(true));
        if route != RequestRoute::Responses {
            object.remove("max_output_tokens");
            object.remove("parallel_tool_calls");
        }
        if codex_developer_prefix(model) {
            if route == RequestRoute::Chat
                && let Some(Value::String(text)) = object.remove("instructions")
                && !text.is_empty()
                && let Some(input) = object.get_mut("input").and_then(Value::as_array_mut)
            {
                input.insert(
                    0,
                    json!({
                        "type":"message", "role":"developer",
                        "content":[{"type":"input_text","text":text}]
                    }),
                );
            } else if route == RequestRoute::Responses && body.get("instructions").is_none() {
                object.remove("instructions");
            }
        }
        object.remove("prompt_cache_retention");
        object.remove("prompt_cache_options");
    }
    normalized
}

/// Build a POST request with a JSON body and provider headers. Its deadline is the caller's:
/// a whole-request one for a reply read at once, a silence limit for a stream.
///
/// `.json()` already sets `Content-Type: application/json`, so any `content-type` entry in
/// `headers` is skipped to avoid sending a duplicate header. The Codex backend rejects a
/// duplicate `Content-Type` with "Unsupported content type".
fn build_upstream_request(
    client: &reqwest::Client,
    url: &str,
    headers: BTreeMap<String, String>,
    body: &Value,
) -> reqwest::RequestBuilder {
    tracing::debug!(%url, "upstream request");
    let mut request = client.post(url).json(body);
    for (key, value) in headers {
        if key.eq_ignore_ascii_case("content-type") {
            continue;
        }
        request = request.header(key, value);
    }
    request
}

fn response_quota(url: &str, headers: &HeaderMap) -> Option<QuotaSnapshot> {
    if url == format!("{CODEX_BASE_URL}{CODEX_RESPONSES_PATH}") {
        quota::codex_headers(headers, &now_iso())
    } else {
        quota::anthropic_headers(headers, &now_iso())
    }
}

async fn send_json(
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    body: Value,
    timeout_ms: u64,
) -> anyhow::Result<UpstreamJsonResponse> {
    send_json_ref(client, url, headers, &body, timeout_ms).await
}

/// [`send_json`] for a body the caller keeps, so a retry sends the same one
/// without a copy.
async fn send_json_ref(
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    body: &Value,
    timeout_ms: u64,
) -> anyhow::Result<UpstreamJsonResponse> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-sonnet-4-6")
        .to_string();
    let response = build_upstream_request(&client, &url, headers, body)
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await?;
    let mut status = StatusCode::from_u16(response.status().as_u16())?;
    let headers = response.headers().clone();
    let mut quota = response_quota(&url, &headers);
    let retry_hint = retry_hint_from(&headers, SystemTime::now());
    let bytes = response.bytes().await?;
    let codex = url == format!("{CODEX_BASE_URL}{CODEX_RESPONSES_PATH}");
    let body = decode_upstream_body(&headers, &bytes, &model, |name, event| {
        if codex
            && (name == "codex.rate_limits" || event["type"] == "codex.rate_limits")
            && let Some(snapshot) = quota::codex_event(name, event, &now_iso())
        {
            quota = Some(snapshot);
        }
    });
    if status.is_success() && is_decoded_upstream_error(&body) {
        status = StatusCode::BAD_GATEWAY;
    }
    if status.is_success() {
        tracing::debug!(%url, model = %model, status = status.as_u16(), "upstream response");
    } else {
        tracing::warn!(%url, model = %model, status = status.as_u16(), "upstream error response");
    }
    Ok(UpstreamJsonResponse {
        status,
        body,
        retry_hint,
        quota,
    })
}

/// Anthropic's model list, in one page. The API's default page is 20 models,
/// and a model past it would read as one anthropic does not serve; 1000 is the
/// largest page the List Models API takes.
fn anthropic_models_url() -> String {
    format!("{ANTHROPIC_BASE_URL}/v1/models?limit=1000")
}

async fn send_get(
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    timeout_ms: u64,
) -> anyhow::Result<Value> {
    let mut request = client
        .get(&url)
        .timeout(std::time::Duration::from_millis(timeout_ms));
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    if !status.is_success() {
        anyhow::bail!("GET {url} returned {status}");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Open an upstream stream whose one deadline is `silence_ms`: the longest it may send
/// nothing, before its response starts and between chunks. A deadline on the whole response
/// would cut healthy long generations and cool the Account serving them.
async fn send_stream(
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    body: Value,
    silence_ms: u64,
) -> anyhow::Result<UpstreamSseResponse> {
    send_stream_ref(client, url, headers, &body, silence_ms).await
}

/// [`send_stream`] for a body the caller keeps, so a retry sends the same one
/// without a copy.
async fn send_stream_ref(
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    body: &Value,
    silence_ms: u64,
) -> anyhow::Result<UpstreamSseResponse> {
    let silence = Duration::from_millis(silence_ms);
    let response = tokio::time::timeout(
        silence,
        build_upstream_request(&client, &url, headers, body).send(),
    )
    .await
    .map_err(|_| silence_error(silence))??;
    let status = StatusCode::from_u16(response.status().as_u16())?;
    let quota = response_quota(&url, response.headers());
    if status.is_success() {
        tracing::debug!(%url, status = status.as_u16(), "upstream stream opened");
    } else {
        tracing::warn!(%url, status = status.as_u16(), "upstream stream error");
    }
    Ok(UpstreamSseResponse {
        status,
        retry_hint: retry_hint_from(response.headers(), SystemTime::now()),
        quota,
        body: until_silent(
            Box::pin(response.bytes_stream().map_err(anyhow::Error::from)),
            silence,
        ),
    })
}

/// What a stream fails with once it has sent nothing for its whole silence limit.
fn silence_error(silence: Duration) -> anyhow::Error {
    anyhow::anyhow!(
        "upstream sent nothing for {} ms (stream-messages-ms)",
        silence.as_millis()
    )
}

/// `input`, ended by [`silence_error`] the first time it goes `silence` without a chunk.
fn until_silent(mut input: UpstreamSseStream, silence: Duration) -> UpstreamSseStream {
    Box::pin(try_stream! {
        loop {
            match tokio::time::timeout(silence, input.next()).await {
                Ok(Some(chunk)) => yield chunk?,
                Ok(None) => break,
                Err(_) => Err(silence_error(silence))?,
            }
        }
    })
}

/// How long an upstream response asks to be left alone: `retry-after-ms`, the finer of the
/// two and the one the vendors' own SDKs read first, else `retry-after` as seconds or as an
/// HTTP date. `None` when neither is sent or neither parses.
fn retry_hint_from(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let header = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
    if let Some(ms) = header("retry-after-ms").and_then(decimal) {
        return Some(seconds_hint(ms / 1000.0));
    }
    let value = header("retry-after")?;
    if let Some(seconds) = decimal(value) {
        return Some(seconds_hint(seconds));
    }
    // An HTTP date; one already past asks for no wait at all.
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        SystemTime::from(date)
            .duration_since(now)
            .unwrap_or_default(),
    )
}

/// A plain decimal number: digits and at most one point. `f64`'s own parser also takes `inf`,
/// `NaN`, a sign and an exponent, none of which is a wait a vendor would name.
fn decimal(value: &str) -> Option<f64> {
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let points = value.bytes().filter(|&byte| byte == b'.').count();
    if digits == 0 || points > 1 || digits + points != value.len() {
        return None;
    }
    value.parse().ok()
}

/// A wait of `seconds`. One too long for a `Duration` is the longest there is, which the
/// Cooldown caps anyway.
fn seconds_hint(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
}

/// The grok relay's chat endpoint. `/v1` rides on the base constant because
/// the proxy serves nothing without it: dropping it answers an nginx 404.
fn grok_chat_url() -> String {
    format!("{GROK_CHAT_BASE_URL}/chat/completions")
}

/// Send one grok relay call, retrying once when the proxy's version gate
/// answers 426 with a floor the relay has not adopted yet. The gate is
/// checked before any generation, so the retry is free of duplicate work;
/// once the version is learned it stays adopted for the process lifetime,
/// so the retry happens at most once per floor bump.
async fn send_grok_json(
    client: reqwest::Client,
    account: &AvailableAccount,
    body: Value,
    timeout_ms: u64,
) -> anyhow::Result<UpstreamJsonResponse> {
    let url = grok_chat_url();
    let first = send_json(
        client.clone(),
        url.clone(),
        grok_chat_headers(account),
        body.clone(),
        timeout_ms,
    )
    .await?;
    if first.status.as_u16() == 426 && learn_grok_client_version(&first.body.to_string()).is_some()
    {
        return send_json(client, url, grok_chat_headers(account), body, timeout_ms).await;
    }
    Ok(first)
}

/// The stream twin of [`send_grok_json`]. A 426 error body is a short JSON
/// document, not an event stream, so it is read whole: learned floors retry,
/// unlearnable ones surface as a one-event stream carrying the error.
async fn send_grok_stream(
    client: reqwest::Client,
    account: &AvailableAccount,
    body: Value,
    silence_ms: u64,
) -> anyhow::Result<UpstreamSseResponse> {
    let url = grok_chat_url();
    let first = send_stream(
        client.clone(),
        url.clone(),
        grok_chat_headers(account),
        body.clone(),
        silence_ms,
    )
    .await?;
    if first.status.as_u16() != 426 {
        return Ok(first);
    }
    let bytes = first.body.try_collect::<Vec<Bytes>>().await?.concat();
    let text = String::from_utf8_lossy(&bytes).to_string();
    if learn_grok_client_version(&text).is_some() {
        return send_stream(client, url, grok_chat_headers(account), body, silence_ms).await;
    }
    Ok(UpstreamSseResponse {
        status: first.status,
        retry_hint: first.retry_hint,
        quota: first.quota,
        body: Box::pin(futures_util::stream::once(async move {
            Ok::<Bytes, anyhow::Error>(Bytes::from(bytes))
        })),
    })
}

/// Send one antigravity generate call to `base` and return the upstream's own
/// reply. A 426 naming a minimum Hub version raises `floor` and is retried once
/// with it; the route translates whatever comes back.
async fn send_antigravity_json(
    client: reqwest::Client,
    base: &str,
    floor: &VersionFloor,
    account: &AvailableAccount,
    envelope: Value,
    timeout_ms: u64,
) -> anyhow::Result<UpstreamJsonResponse> {
    let url = format!("{base}{ANTIGRAVITY_GENERATE_PATH}");
    let sent = floor.current();
    let first = send_json_ref(
        client.clone(),
        url.clone(),
        antigravity_headers_for(account, &sent),
        &envelope,
        timeout_ms,
    )
    .await?;
    if first.status.as_u16() == 426
        && let Some(version) = floor.after_426(&first.body.to_string(), &sent)
    {
        return send_json_ref(
            client,
            url,
            antigravity_headers_for(account, &version),
            &envelope,
            timeout_ms,
        )
        .await;
    }
    Ok(first)
}

/// An antigravity reply in the shape the rest of the relay reads: the envelope
/// unwrapped into Chat on success, and the provider's own `retryDelay` taken as
/// the retry hint when no header named one.
fn antigravity_json(mut response: UpstreamJsonResponse, model: &str) -> UpstreamJsonResponse {
    if response.status.is_success() {
        let gemini = antigravity_unwrap(response.body);
        response.body = crate::translate::antigravity_response(&gemini, model);
    } else if response.retry_hint.is_none() {
        // Cloud Code names its wait in the body, not in a header.
        response.retry_hint = antigravity_retry_delay(&response.body);
    }
    response
}

/// The stream twin of [`send_antigravity_json`]. A streamed Gemini chunk stays
/// in its own dialect here: `transform_sse_event` rewrites each one to Chat and
/// then to the client's dialect, so the frame splitting stays in one place.
async fn send_antigravity_stream(
    client: reqwest::Client,
    base: &str,
    floor: &VersionFloor,
    account: &AvailableAccount,
    envelope: Value,
    silence_ms: u64,
) -> anyhow::Result<UpstreamSseResponse> {
    let url = format!("{base}{ANTIGRAVITY_STREAM_PATH}");
    let sent = floor.current();
    let first = send_stream_ref(
        client.clone(),
        url.clone(),
        antigravity_headers_for(account, &sent),
        &envelope,
        silence_ms,
    )
    .await?;
    if first.status.is_success() {
        return Ok(first);
    }
    let (first, text) = antigravity_stream_error(first).await?;
    if first.status.as_u16() == 426
        && let Some(version) = floor.after_426(&text, &sent)
    {
        let retried = send_stream_ref(
            client,
            url,
            antigravity_headers_for(account, &version),
            &envelope,
            silence_ms,
        )
        .await?;
        if retried.status.is_success() {
            return Ok(retried);
        }
        return Ok(antigravity_stream_error(retried).await?.0);
    }
    Ok(first)
}

/// A failed stream's body read whole: it is a short JSON document, not an
/// event stream, and it carries the 426 floor and the `retryDelay` hint.
async fn antigravity_stream_error(
    response: UpstreamSseResponse,
) -> anyhow::Result<(UpstreamSseResponse, String)> {
    let bytes = response.body.try_collect::<Vec<Bytes>>().await?.concat();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let retry_hint = response.retry_hint.or_else(|| {
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|body| antigravity_retry_delay(&body))
    });
    Ok((
        UpstreamSseResponse {
            status: response.status,
            retry_hint,
            quota: response.quota,
            body: Box::pin(futures_util::stream::once(async move {
                Ok::<Bytes, anyhow::Error>(Bytes::from(bytes))
            })),
        },
        text,
    ))
}

fn decode_upstream_body(
    headers: &HeaderMap,
    bytes: &[u8],
    model: &str,
    observe: impl FnMut(&str, &Value),
) -> Value {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if is_event_stream_content_type(content_type) || looks_like_event_stream_body(bytes) {
        return crate::streaming::observe_responses_sse(&[bytes], model, observe).unwrap_or_else(
            |error| {
                json!({
                    "error": {
                        "message": format!("failed to parse upstream event stream: {error}"),
                        "type": "upstream_error"
                    }
                })
            },
        );
    }

    serde_json::from_slice(bytes).unwrap_or_else(|_| {
        json!({
            "error": {
                "message": String::from_utf8_lossy(bytes)
            }
        })
    })
}

fn is_event_stream_content_type(content_type: &str) -> bool {
    content_type
        .to_ascii_lowercase()
        .starts_with("text/event-stream")
}

fn looks_like_event_stream_body(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|body| {
        let body = body.trim_start();
        body.starts_with("event:") || body.starts_with("data:")
    })
}

fn is_decoded_upstream_error(body: &Value) -> bool {
    body.get("error")
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        == Some("upstream_error")
}

fn non_empty_array(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|value| !value.is_empty())
}

/// The request's `model`, if present and not blank. A request without one is rejected
/// rather than defaulted to a model the caller did not ask for.
fn required_model(body: &Value) -> Option<&str> {
    body.get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

#[cfg(test)]
mod tests {
    mod codex_ws;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use anyhow::{Result, bail};
    use axum::http::{HeaderMap, StatusCode};
    use http_body_util::BodyExt;

    use super::{
        AccountManagers, AppState, BodyLimit, ModelsFuture, RateLimitBucket, RequestRoute,
        StdRwLock, UpstreamClient, UpstreamFuture, UpstreamJsonResponse, UpstreamRequest,
        UpstreamSseFuture, build_upstream_request, cacheable_prefix_fingerprint, conversation_key,
        decode_upstream_body, forward_refusal_event, is_decoded_upstream_error, message_count,
        refresh_model_catalog, route_provider_request,
    };
    use crate::accounts::{AccountManager, RefreshPolicy};
    use crate::config::{CloakingConfig, Config, DebugMode, QuotaConfig, TimeoutConfig};
    use crate::models::{FetchedModels, ModelCatalog};
    use crate::tokens::save_token;
    use crate::types::{AvailableAccount, ProviderId, ProviderKind, TokenData};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::time::Instant;

    #[test]
    fn refusal_stream_event_becomes_deliverable_text() {
        let mut next = 0u64;
        let mut open = None;
        let raw = r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"category":"bio","type":"refusal"}}}"#;
        let out = forward_refusal_event(
            &ProviderId::anthropic(),
            RequestRoute::Messages,
            "message_delta",
            raw,
            &mut next,
            &mut open,
        )
        .expect("refusal is replaced");
        let joined = out.join("");
        assert!(
            joined.contains("content_block_start"),
            "injects a text block"
        );
        assert!(
            joined.contains("safety category: bio"),
            "carries the reason"
        );
        assert!(
            joined.contains("\"stop_reason\":\"end_turn\""),
            "stop_reason rewritten so openclaw treats it as a normal completion"
        );
    }

    #[test]
    fn non_refusal_events_pass_through() {
        let mut next = 0u64;
        let mut open = None;
        // a normal stop passes through (None → normal transform)
        let normal = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#;
        assert!(
            forward_refusal_event(
                &ProviderId::anthropic(),
                RequestRoute::Messages,
                "message_delta",
                normal,
                &mut next,
                &mut open,
            )
            .is_none()
        );
        // content_block_start advances the injection cursor past the used index
        forward_refusal_event(
            &ProviderId::anthropic(),
            RequestRoute::Messages,
            "content_block_start",
            r#"{"type":"content_block_start","index":0}"#,
            &mut next,
            &mut open,
        );
        assert_eq!(next, 1, "next injection index moves past block 0");
        assert_eq!(open, Some(0));
    }

    #[test]
    fn a_retry_hint_reads_each_spelling_and_nothing_else() {
        use std::time::{Duration, SystemTime};
        // 2025-10-09T08:53:20Z
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let hint = |pairs: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().expect("header value"));
            }
            super::retry_hint_from(&headers, now)
        };

        assert_eq!(
            hint(&[("retry-after", "3600")]),
            Some(Duration::from_hours(1))
        );
        assert_eq!(
            hint(&[("retry-after-ms", "1500")]),
            Some(Duration::from_millis(1_500))
        );
        // The finer spelling wins where both are sent, and one that does not parse yields to
        // the other.
        assert_eq!(
            hint(&[("retry-after-ms", "1500"), ("retry-after", "2")]),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(
            hint(&[("retry-after-ms", "soon"), ("retry-after", "2")]),
            Some(Duration::from_secs(2))
        );
        // An HTTP date is the wait until then; one already past asks for none.
        assert_eq!(
            hint(&[("retry-after", "Thu, 09 Oct 2025 09:53:20 GMT")]),
            Some(Duration::from_hours(1))
        );
        assert_eq!(
            hint(&[("retry-after", "Thu, 09 Oct 2025 07:53:20 GMT")]),
            Some(Duration::ZERO)
        );
        // Absent, unparseable and negative are no hint at all, and so is anything but a plain
        // decimal number: f64's own parser would take `inf` and `1e3`.
        assert_eq!(hint(&[]), None);
        assert_eq!(hint(&[("retry-after", "soon")]), None);
        assert_eq!(hint(&[("retry-after", "-5")]), None);
        assert_eq!(hint(&[("retry-after", "inf")]), None);
        assert_eq!(hint(&[("retry-after", "1e3")]), None);
        assert_eq!(hint(&[("retry-after-ms", "NaN")]), None);
        // A fraction is a number, as the vendors' SDKs read it.
        assert_eq!(
            hint(&[("retry-after", "1.5")]),
            Some(Duration::from_millis(1_500))
        );
    }

    /// Which answers to a threaded turn send it again, and as what. The words of an answer
    /// decide nothing; its status does, and for a continue the vendor's code for a thread
    /// that is gone or busy.
    #[tokio::test]
    async fn only_some_answers_send_a_threaded_turn_again() {
        use super::{Answer, Threading, sent_again_as};

        async fn again(threading: &Threading, status: u16, code: &str) -> Option<Threading> {
            let mut answer = Answer::Whole(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: StatusCode::from_u16(status).expect("status"),
                body: serde_json::json!({"type": "error", "error": {
                    "type": "invalid_request_error",
                    "message": "thread: no",
                    "details": {"error_code": code}
                }}),
            });
            let sent_again = sent_again_as(threading, &mut answer).await;
            if let Some((_, vendor)) = &sent_again {
                assert_eq!(vendor, &format!("{status} thread: no"));
            }
            sent_again.map(|(again, _)| again)
        }
        let continuing = Threading::Continue {
            previous_message_id: "msg_1".to_string(),
            from: 2,
        };
        // A success, an expired token, a rate limit and an overloaded vendor are never the
        // thread's, whatever the body says.
        for status in [200, 401, 429, 529] {
            for threading in [Threading::Create, continuing.clone()] {
                assert_eq!(
                    again(&threading, status, "thread_not_found").await,
                    None,
                    "{status}"
                );
            }
        }
        // Any other 4xx may be: a create goes plain, and so does a continue, unless its
        // thread is only gone or busy.
        for status in [400, 403, 404, 413, 422] {
            assert_eq!(again(&Threading::Plain, status, "").await, None);
            assert_eq!(
                again(&Threading::Create, status, "").await,
                Some(Threading::Plain)
            );
            assert_eq!(again(&continuing, status, "").await, Some(Threading::Plain));
            for code in [
                "thread_not_found",
                "thread_already_continued",
                "thread_continue_in_flight",
            ] {
                assert_eq!(
                    again(&continuing, status, code).await,
                    Some(Threading::Create)
                );
            }
        }
        // A vendor fault is the thread's only where the thread was asked for.
        for status in [500, 502, 503] {
            assert_eq!(again(&Threading::Plain, status, "").await, None);
            assert_eq!(again(&Threading::Create, status, "").await, None);
            assert_eq!(again(&continuing, status, "").await, Some(Threading::Plain));
        }
    }

    #[test]
    fn upstream_request_sends_single_content_type() {
        let headers = BTreeMap::from([
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Accept".to_string(), "text/event-stream".to_string()),
            ("Authorization".to_string(), "Bearer token".to_string()),
        ]);
        let body = json!({"model": "gpt-5.5", "stream": true});
        let request = build_upstream_request(
            &reqwest::Client::new(),
            "https://chatgpt.com/backend-api/codex/responses",
            headers,
            &body,
        )
        .build()
        .expect("request builds");
        let content_types: Vec<_> = request
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .collect();
        assert_eq!(content_types.len(), 1, "exactly one Content-Type header");
        assert_eq!(content_types[0], "application/json");
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream"),
        );
    }

    #[derive(Default)]
    struct CapturingUpstream {
        calls: Mutex<Vec<String>>,
        fetch_fails: std::sync::atomic::AtomicBool,
    }

    impl UpstreamClient for CapturingUpstream {
        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("generic chat not used in refresh fallback test")
        }

        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("generic stream not used in refresh fallback test")
        }

        fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture {
            self.calls
                .lock()
                .expect("calls lock")
                .push(request.account.token.email);
            Box::pin(async {
                Ok(UpstreamJsonResponse {
                    retry_hint: None,
                    quota: None,
                    status: StatusCode::OK,
                    body: json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{"type": "text", "text": "pong"}],
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    }),
                })
            })
        }

        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("stream not used in refresh fallback test")
        }

        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("count_tokens not used in refresh fallback test")
        }

        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("codex not used in refresh fallback test")
        }

        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("codex stream not used in refresh fallback test")
        }

        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> ModelsFuture {
            let fails = self.fetch_fails.load(std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                if fails {
                    anyhow::bail!("simulated model list fetch failure");
                }
                Ok(FetchedModels::new(Vec::new()))
            })
        }
    }

    /// Succeeds with a cache read the test chooses, so an assertion about the billed cache
    /// read is about the number the upstream reported rather than about zero, which a log
    /// line that read nothing would also print.
    struct ReportingUpstream {
        input: i64,
        cache_read: i64,
    }

    impl UpstreamClient for ReportingUpstream {
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            let (input, cache_read) = (self.input, self.cache_read);
            Box::pin(async move {
                Ok(UpstreamJsonResponse {
                    retry_hint: None,
                    quota: None,
                    status: StatusCode::OK,
                    body: json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{"type": "text", "text": "pong"}],
                        "usage": {
                            "input_tokens": input,
                            "output_tokens": 7,
                            "cache_read_input_tokens": cache_read
                        }
                    }),
                })
            })
        }

        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("stream not used in the cache-log test")
        }

        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("count_tokens not used in the cache-log test")
        }

        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("codex not used in the cache-log test")
        }

        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("codex stream not used in the cache-log test")
        }

        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("generic chat not used in the cache-log test")
        }

        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("generic stream not used in the cache-log test")
        }

        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> ModelsFuture {
            Box::pin(async { Ok(FetchedModels::new(Vec::new())) })
        }
    }

    fn token(email: &str, access_token: &str, expires_at: &str) -> TokenData {
        TokenData {
            access_token: access_token.to_string(),
            refresh_token: format!("{access_token}-refresh"),
            email: email.to_string(),
            expires_at: expires_at.to_string(),
            account_uuid: email.to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        }
    }

    #[test]
    fn codex_buffered_quota_reads_named_events_and_headers_only_from_codex() {
        let mut headers = HeaderMap::new();
        headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        headers.insert("x-codex-primary-used-percent", "37".parse().unwrap());
        assert!(super::response_quota("https://example.org/responses", &headers).is_none());
        let url = format!("{}{}", super::CODEX_BASE_URL, super::CODEX_RESPONSES_PATH);
        let mut quota = super::response_quota(&url, &headers).unwrap();
        assert_eq!(quota.to_json()["windows"]["5h"]["usedPct"], 37.);
        let data=b"event: codex.rate_limits\ndata: {\"rate_limits\":{\"primary\":{\"used_percent\":17,\"window_minutes\":10080}}}\n\n";
        decode_upstream_body(&headers, data, "test", |name, event| {
            quota = crate::quota::codex_event(name, event, &super::now_iso()).unwrap();
        });
        assert_eq!(quota.to_json()["windows"]["week"]["usedPct"], 17.);
    }

    #[test]
    fn decode_upstream_body_drains_event_stream_payloads() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );

        let body = decode_upstream_body(
            &headers,
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.4\"}}\n\n"
            )
            .as_bytes(),
            "gpt-5.4",
            |_,_| {},
        );

        assert_eq!(body["id"], "resp_1");
        assert_eq!(body["output_text"], "ok");
    }

    #[test]
    fn decode_upstream_body_drains_event_stream_payloads_without_event_stream_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );

        let body = decode_upstream_body(
            &headers,
            concat!(
                "event: response.output_text.delta\n",
                "data: {\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.4\"}}\n\n"
            )
            .as_bytes(),
            "gpt-5.4",
            |_,_| {},
        );

        assert_eq!(body["id"], "resp_1");
        assert_eq!(body["output_text"], "ok");
    }

    #[test]
    fn invalid_utf8_in_a_buffered_event_stream_is_an_upstream_failure() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "text/event-stream".parse().unwrap());
        let body = decode_upstream_body(
            &headers,
            b"event: response.completed\ndata: \xff\n\n",
            "model",
            |_, _| {},
        );
        assert!(is_decoded_upstream_error(&body));
    }

    #[test]
    fn decode_upstream_body_flags_event_stream_failures() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );

        let body = decode_upstream_body(
            &headers,
            concat!(
                "event: response.failed\n",
                "data: {\"error\":{\"message\":\"model overloaded\"}}\n\n"
            )
            .as_bytes(),
            "gpt-5.4",
            |_, _| {},
        );

        assert!(is_decoded_upstream_error(&body));
        assert_eq!(body["error"]["message"], "model overloaded");
    }

    /// An upstream whose send fails like reqwest's, with the cause carried as a source.
    ///
    /// The strings are the ones reqwest actually produces for these two shapes (measured
    /// against the locked `reqwest`/`hyper`, not invented), so the recorded text is
    /// representative rather than merely well-formed. The outermost message is reqwest's
    /// and says only that a request was sent.
    struct FailingUpstream;

    impl UpstreamClient for FailingUpstream {
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            Box::pin(async {
                Err(anyhow::anyhow!(
                    "client error (SendRequest): connection error: Connection reset by peer \
                     (os error 104)"
                )
                .context("error sending request for url (https://upstream.example/v1/messages)"))
            })
        }

        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            Box::pin(async {
                Err(anyhow::anyhow!(
                    "client error (SendRequest): connection closed before message completed"
                )
                .context("error sending request for url (https://upstream.example/v1/messages)"))
            })
        }

        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("count_tokens not used here")
        }

        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("codex not used here")
        }

        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("codex stream not used here")
        }

        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!("generic chat not used here")
        }

        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!("generic stream not used here")
        }

        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> ModelsFuture {
            Box::pin(async { Ok(FetchedModels::new(Vec::new())) })
        }
    }

    /// A transport failure used to record only `error.to_string()`, so every failure of
    /// this shape wrote the same `server: error sending request for url (...)`. A connect
    /// timeout, a connection reset and a socket that went silent were one string, and the
    /// silent one cost a two-round investigation. The cause has to reach `lastError`, and
    /// it has to stay behind the `server: ` prefix `record_failure` composes.
    #[tokio::test]
    async fn a_transport_failure_records_its_cause_not_only_the_outermost_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "alice@example.com",
                "anthropic-access-alice",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save alice");
        let state = test_state(tmp.path(), Arc::new(FailingUpstream));

        let response = route_provider_request(
            &state,
            &HeaderMap::new(),
            &json!({
                "model": "claude-sonnet-4-6",
                "messages": [{"role": "user", "content": "reply exactly: pong"}]
            }),
            RequestRoute::Messages,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

        let recorded = {
            let manager = state.account_managers.anthropic.lock().await;
            manager.snapshots().remove(0)["lastError"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };

        assert!(
            recorded.starts_with("server: "),
            "the kind prefix the tests and the admin payload rely on must survive: {recorded}"
        );
        assert!(
            recorded.contains("error sending request for url"),
            "the outermost message is still expected: {recorded}"
        );
        assert!(
            recorded.contains("Connection reset by peer (os error 104)"),
            "the distinguishing cause was dropped, which is the bug: {recorded}"
        );
    }

    #[test]
    fn pending_usage_write_does_not_hold_the_pool_or_lose_a_later_outcome() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let login = token("a", "valid", "2099-01-01T00:00:00Z");
            save_token(tmp.path(), &login).unwrap();
            save_token(tmp.path(), &token("b", "expired", "2000-01-01T00:00:00Z")).unwrap();
            let state = test_state(tmp.path(), Arc::new(CapturingUpstream::default()));
            let pool = &state.account_managers.anthropic;
            let mut accounts = AccountManager::new(
                tmp.path().into(),
                login.provider.clone(),
                BTreeMap::new(),
                crate::config::RotationMode::Priority,
                |_| {
                    Box::pin(async {
                        Err(crate::types::RefreshTokenExhaustedError::new(
                            "invalid_grant",
                            None,
                            None,
                        )
                        .into())
                    })
                },
                RefreshPolicy::default(),
            );
            accounts.load().unwrap();
            *pool.lock().await = accounts;
            let account = pool.lock().await.account("a").unwrap();
            // Hold the only blocking worker while a second selection and a refresh run.
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let mut first = Box::pin(super::record_provider_success(
                &state, &account, None, "model", None,
            ));
            assert!(
                futures_util::poll!(&mut first).is_pending(),
                "usage was written on the runtime thread"
            );
            assert!(
                pool.try_lock()
                    .unwrap()
                    .account_for("second")
                    .account
                    .is_some()
            );
            drop(first);
            let mut second = Box::pin(AccountManager::refreshed_account(
                pool,
                "b",
                super::RefreshSource::Background,
            ));
            assert!(
                futures_util::poll!(&mut second).is_pending(),
                "refresh failure bypassed the ordered writer"
            );
            release.send(()).unwrap();
            busy.await.unwrap().unwrap();
            assert!(second.await.unwrap().is_none());
            let restored = manager(tmp.path(), login.provider).snapshots();
            assert_eq!(restored[0]["totalSuccesses"], 1);
            assert_eq!(restored[1]["totalFailures"], 1);
        });
    }

    fn refreshing_pool(dir: &std::path::Path) -> (AppState, Arc<tokio::sync::Notify>) {
        save_token(dir, &token("a", "expired", "2000-01-01T00:00:00Z")).unwrap();
        save_token(dir, &token("b", "valid", "2099-01-01T00:00:00Z")).unwrap();
        let resume = Arc::new(tokio::sync::Notify::new());
        let waiting = resume.clone();
        let mut pool = AccountManager::new(
            dir.into(),
            ProviderId::anthropic(),
            BTreeMap::new(),
            crate::config::RotationMode::RoundRobin,
            move |refresh| {
                assert_eq!(refresh, "expired-refresh");
                let waiting = waiting.clone();
                Box::pin(async move {
                    waiting.notified().await;
                    Ok(token("a", "new", "2099-01-01T00:00:00Z"))
                })
            },
            RefreshPolicy::default(),
        );
        pool.load().unwrap();
        let mut state = test_state(dir, Arc::new(CapturingUpstream::default()));
        Arc::get_mut(&mut state.account_managers).unwrap().anthropic =
            tokio::sync::Mutex::new(pool);
        (state, resume)
    }

    #[tokio::test]
    async fn refresh_waits_only_for_the_same_account_and_reuses_its_new_token() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, resume) = refreshing_pool(tmp.path());
        let select = |key| super::next_provider_account(&state, ProviderId::anthropic(), key);
        let mut first = Box::pin(select("one"));
        assert!(futures_util::poll!(&mut first).is_pending());
        let mut same = Box::pin(select("one"));
        assert!(futures_util::poll!(&mut same).is_pending());
        let other = tokio::time::timeout(std::time::Duration::from_secs(1), select("two"))
            .await
            .expect("refresh for a blocked b")
            .unwrap();
        assert_eq!(other.token.email, "b");
        resume.notify_one();
        assert_eq!(first.await.unwrap().token.access_token, "new");
        let reused = tokio::time::timeout(std::time::Duration::from_secs(1), same)
            .await
            .expect("a second refresh was started")
            .unwrap();
        assert_eq!(reused.token.access_token, "new");
    }

    #[tokio::test]
    async fn cancelled_refresh_hands_the_exchange_to_the_first_waiter() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, resume) = refreshing_pool(tmp.path());
        let select = || super::next_provider_account(&state, ProviderId::anthropic(), "one");
        let mut leader = Box::pin(select());
        let mut first = Box::pin(select());
        let mut second = Box::pin(select());
        assert!(futures_util::poll!(&mut leader).is_pending());
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(leader);
        resume.notify_one();
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(first, second)
        })
        .await
        .expect("queued callers did not resume the refresh");
        assert_eq!(first.unwrap().token.access_token, "new");
        assert_eq!(second.unwrap().token.access_token, "new");
    }

    #[test]
    fn a_delayed_refresh_failure_does_not_cool_a_replacement_login() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            save_token(tmp.path(), &token("a", "expired", "2000-01-01T00:00:00Z")).unwrap();
            save_token(tmp.path(), &token("b", "valid", "2099-01-01T00:00:00Z")).unwrap();
            let state = test_state(tmp.path(), Arc::new(CapturingUpstream::default()));
            let pool = &state.account_managers.anthropic;
            let sibling = pool.lock().await.account("b").unwrap();
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let mut write = Box::pin(super::record_provider_refusal(
                &state,
                &sibling.provider,
                &sibling,
            ));
            assert!(futures_util::poll!(&mut write).is_pending());
            let mut selection = Box::pin(super::next_provider_account(
                &state,
                ProviderId::anthropic(),
                "one",
            ));
            assert!(futures_util::poll!(&mut selection).is_pending());
            save_token(tmp.path(), &token("a", "login", "2099-01-01T00:00:00Z")).unwrap();
            pool.lock().await.reload().unwrap();
            release.send(()).unwrap();
            busy.await.unwrap().unwrap();
            write.await;
            assert!(selection.await.is_err());
            let row = &pool.lock().await.snapshots()[0];
            assert_eq!(row["totalFailures"], 1);
            assert_eq!(row["failureCount"], 0);
            assert_eq!(row["available"], true);
            assert!(row["lastError"].is_null());
        });
    }

    #[tokio::test]
    async fn catalog_refresh_cannot_overwrite_a_new_login_or_reactivate_a_disabled_account() {
        for disable in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (state, resume) = refreshing_pool(tmp.path());
            let mut refresh = Box::pin(super::catalog_account(&state, ProviderKind::Anthropic));
            assert!(futures_util::poll!(&mut refresh).is_pending());
            {
                let mut pool = state
                    .account_managers
                    .anthropic
                    .try_lock()
                    .expect("catalog refresh held the pool lock");
                if disable {
                    pool.disable("a").unwrap();
                } else {
                    save_token(tmp.path(), &token("a", "login", "2099-01-01T00:00:00Z")).unwrap();
                    pool.reload().unwrap();
                }
            }
            resume.notify_one();
            let result = refresh.await;
            let tokens =
                crate::tokens::load_all_tokens(tmp.path(), Some(&ProviderId::anthropic())).unwrap();
            let saved = tokens.iter().find(|t| t.email == "a");
            if disable {
                assert!(result.is_none());
                assert!(saved.is_none());
            } else {
                assert_eq!(saved.unwrap().access_token, "login");
                assert_eq!(result.unwrap().token.access_token, "login");
            }
        }
    }

    #[tokio::test]
    async fn route_tries_next_account_when_first_refresh_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "alice@example.com",
                "anthropic-access-alice",
                "2000-01-01T00:00:00Z",
            ),
        )
        .expect("save alice");
        save_token(
            tmp.path(),
            &token(
                "bob@example.com",
                "anthropic-access-bob",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save bob");

        let upstream = Arc::new(CapturingUpstream::default());
        let state = test_state(tmp.path(), upstream.clone());

        let response = route_provider_request(
            &state,
            &HeaderMap::new(),
            &json!({
                "model": "claude-sonnet-4-6",
                "messages": [{"role": "user", "content": "reply exactly: pong"}]
            }),
            RequestRoute::Messages,
        )
        .await;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body = serde_json::from_slice::<Value>(&body).expect("json body");

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["content"][0]["text"], "pong");
        assert_eq!(
            *upstream.calls.lock().expect("calls lock"),
            ["bob@example.com"]
        );
    }

    /// The fields of one captured event, as `(name, value)` pairs.
    type CapturedFields = Vec<Vec<(String, String)>>;

    /// Records every `tracing` event as its fields, so a test can assert what a log line
    /// carries rather than how it happens to render.
    #[derive(Clone, Default)]
    struct CapturedEvents(Arc<std::sync::Mutex<CapturedFields>>);

    impl tracing::Subscriber for CapturedEvents {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut capture = FieldCapture::default();
            event.record(&mut capture);
            let mut fields = vec![
                ("target".to_string(), event.metadata().target().to_string()),
                ("level".to_string(), event.metadata().level().to_string()),
            ];
            fields.extend(capture.0);
            self.0.lock().expect("capture lock").push(fields);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[derive(Default)]
    struct FieldCapture(Vec<(String, String)>);

    impl tracing::field::Visit for FieldCapture {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0
                .push((field.name().to_string(), format!("{value:?}")));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push((field.name().to_string(), value.to_string()));
        }
    }

    /// The process-wide capture, installed once.
    ///
    /// This is a global subscriber rather than `subscriber::set_default`, which is
    /// thread-local. The thread-local version failed about once in 30 runs under a loaded,
    /// parallel harness, always with an empty capture: the events were emitted somewhere the
    /// guard did not reach, so nothing recorded them. Rather than explain that, the test
    /// stops depending on it. Events are attributed by the `conversation` field, which is
    /// unique to this test, so a concurrently running test that emits the same
    /// "account selected" message cannot be counted here.
    static CAPTURE: std::sync::OnceLock<Arc<std::sync::Mutex<CapturedFields>>> =
        std::sync::OnceLock::new();

    fn capture() -> Arc<std::sync::Mutex<CapturedFields>> {
        CAPTURE
            .get_or_init(|| {
                let store = Arc::new(std::sync::Mutex::new(CapturedFields::new()));
                // A process can hold one global subscriber. If something else claimed it
                // first the capture stays empty and the test fails loudly, which is the
                // correct outcome: a silent pass would retire the coverage this test exists
                // for. Nothing in this crate installs one in a test.
                let _ = tracing::subscriber::set_global_default(CapturedEvents(store.clone()));
                store
            })
            .clone()
    }

    /// The conversations this test drives, and the only events it counts.
    const OWNED_CONVERSATIONS: [&str; 3] = ["conversation-a", "conversation-b", "conversation-c"];

    /// The selection lines this test caused, in order. Another test's events are filtered
    /// out by conversation, so a shared capture cannot change the count.
    fn selections_for_this_test(events: &CapturedFields) -> Vec<&Vec<(String, String)>> {
        events
            .iter()
            .filter(|fields| {
                fields
                    .iter()
                    .any(|(key, value)| key == "message" && value.contains("account selected"))
            })
            .filter(|fields| {
                fields.iter().any(|(key, value)| {
                    key == "conversation" && OWNED_CONVERSATIONS.contains(&value.as_str())
                })
            })
            .collect()
    }

    /// One field off a captured event, with the quotes a `Debug`-recorded value
    /// carries stripped, so an assertion is about the value and not its form.
    fn field_of<'a>(fields: &'a [(String, String)], name: &str) -> &'a str {
        for (key, value) in fields {
            if key == name {
                return value.trim_matches('"');
            }
        }
        panic!("no {name} field in {fields:?}")
    }

    /// Whether one captured event carries `name` with exactly `value`, quotes stripped the
    /// way `field_of` strips them.
    fn field_is(fields: &[(String, String)], name: &str, value: &str) -> bool {
        fields
            .iter()
            .any(|(key, field)| key == name && field.trim_matches('"') == value)
    }

    /// The lines named `message` that belong to this test. The capture is shared and global,
    /// so each line is picked out by a value only this test can produce — a session name or
    /// an account — rather than by counting every event the process emits.
    fn lines_named<'a>(
        events: &'a CapturedFields,
        message: &str,
        name: &str,
        value: &str,
    ) -> Vec<&'a [(String, String)]> {
        events
            .iter()
            .filter(|fields| {
                field_is(fields.as_slice(), "message", message)
                    && field_is(fields.as_slice(), name, value)
            })
            .map(Vec::as_slice)
            .collect()
    }

    /// AC-1's operator-visible half: a `priority:` entry that names nothing is a warning and
    /// never a refusal. The accessor it is built on is unit-tested in `tests/accounts.rs`;
    /// what this pins is that the startup path actually emits it, so deleting the wiring
    /// fails a test instead of silently deciding nothing.
    #[test]
    fn a_priority_entry_that_names_nothing_is_warned_about_at_startup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "alice@example.com",
                "anthropic-access-alice",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save alice");
        let mut config = test_config(tmp.path().to_path_buf());
        config.priority.insert(
            "anthropic".to_string(),
            std::collections::BTreeMap::from([
                ("alice@example.com".to_string(), 1),
                ("ghost@example.com".to_string(), 2),
            ]),
        );
        config.priority.insert(
            "mystery".to_string(),
            std::collections::BTreeMap::from([("x@example.com".to_string(), 1)]),
        );

        let captured = capture();
        // The managers are what the relay serves from; the warning is a side effect of
        // building them, so they are kept alive for the capture to be complete.
        let managers = super::build_account_managers(&config);
        drop(managers);

        let events = captured.lock().expect("capture lock");
        let unknown_account = "priority names an account this pool does not hold; a reload or restart that adds it applies it";
        assert_eq!(
            lines_named(&events, unknown_account, "account", "ghost@example.com").len(),
            1,
            "the unknown account key was not warned about once"
        );
        assert!(
            events
                .iter()
                .any(|fields| field_is(fields, "provider", "mystery")
                    && field_of(fields, "message").contains("priority names a provider")),
            "the unknown provider was not warned about: {events:?}"
        );
        // The key that names a real Account stays quiet, so the warning is not noise on
        // every start. Only the warning counts: tests running beside this one log their own
        // lines for alice into the same capture.
        assert!(
            lines_named(&events, unknown_account, "account", "alice@example.com").is_empty(),
            "a configured Account was warned about"
        );
    }

    /// Every Pool is built with the rotation `rotation:` sets for it, a configured Pool as well
    /// as a built-in one, and a Pool the map leaves out rotates by Priority.
    #[test]
    fn each_pool_is_built_with_the_rotation_the_config_sets_for_it() {
        use crate::config::RotationMode::{Priority, RoundRobin};
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(tmp.path().to_path_buf());
        for id in ["groq", "mistral"] {
            config.providers.insert(
                id.to_string(),
                crate::config::ConfiguredProvider {
                    base_url: format!("https://{id}.example/v1"),
                    models: BTreeMap::new(),
                },
            );
        }
        for id in ["codex", "groq"] {
            config.rotation.insert(id.to_string(), RoundRobin);
        }

        let managers = super::build_account_managers(&config);

        let rotations: BTreeMap<String, crate::config::RotationMode> = managers
            .pools()
            .into_iter()
            .map(|(provider, manager)| {
                let rotation = manager.try_lock().expect("unshared").rotation();
                (provider.to_string(), rotation)
            })
            .collect();
        assert_eq!(
            rotations,
            BTreeMap::from([
                ("anthropic".to_string(), Priority),
                ("codex".to_string(), RoundRobin),
                ("grok".to_string(), Priority),
                ("antigravity".to_string(), Priority),
                ("groq".to_string(), RoundRobin),
                ("mistral".to_string(), Priority),
            ])
        );
    }

    /// The line Rotation logs is the only place that says which account a conversation
    /// landed on and why, and it had no test: a field could be renamed or dropped with
    /// nothing to notice, which is the same blindness `--version` had. The request path
    /// is not needed to reach it — the decision emits it.
    ///
    /// The fixture carries two accounts on one provider, a second conversation and a
    /// second provider, because a single-account fixture passes while the line logs
    /// constants: every value it asserts is then also the only value it could print.
    /// So each assertion below compares two decisions against each other, or against
    /// the account the decision actually returned, rather than against a literal.
    #[tokio::test]
    async fn the_selection_logs_the_conversation_the_account_and_the_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "alice@example.com",
                "anthropic-access-alice",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save alice");
        save_token(
            tmp.path(),
            &token(
                "bob@example.com",
                "anthropic-access-bob",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save bob");
        let mut carol = token(
            "carol@example.com",
            "codex-access-carol",
            "2030-01-01T00:00:00Z",
        );
        carol.provider = ProviderId::codex();
        save_token(tmp.path(), &carol).expect("save carol");
        let upstream = Arc::new(CapturingUpstream::default());
        let state = test_state(tmp.path(), upstream);

        let captured = capture();

        // conversation-a twice: no affinity entry, then the one it just recorded.
        let a_first =
            super::next_provider_account(&state, ProviderId::anthropic(), "conversation-a")
                .await
                .expect("conversation-a, first");
        let a_again =
            super::next_provider_account(&state, ProviderId::anthropic(), "conversation-a")
                .await
                .expect("conversation-a, second");
        // A new conversation is handed the serving account of smallest Priority, and with
        // no Priority and no quota reading that is the same one alice's is. The only thing that
        // moves it is a state the account cannot serve in, so park alice the way an upstream
        // billing rejection does and let the log line follow the move (AC-2, AC-3).
        {
            let mut manager = state.account_managers.anthropic.lock().await;
            manager.record_billing_cooldown(&a_first.token.email, "insufficient credits");
        }
        let b = super::next_provider_account(&state, ProviderId::anthropic(), "conversation-b")
            .await
            .expect("conversation-b");
        // A different provider, so the logged provider cannot be a constant.
        let c = super::next_provider_account(&state, ProviderId::codex(), "conversation-c")
            .await
            .expect("conversation-c");

        // What the fixture guarantees, stated so the assertions below are checkable:
        // the repeat holds its account, a new conversation moves to the other one, and
        // codex has only carol.
        assert_eq!(a_first.token.email, a_again.token.email);
        assert_ne!(
            a_first.token.email, b.token.email,
            "the fixture needs two anthropic accounts for this test to mean anything"
        );
        assert_eq!(c.token.email, "carol@example.com");

        let events = captured.lock().expect("capture lock");
        let selected = selections_for_this_test(&events);
        assert_eq!(
            selected.len(),
            4,
            "one line per decision, for {OWNED_CONVERSATIONS:?}: {events:?}"
        );
        for line in &selected {
            assert_eq!(field_of(line, "target"), "pengepul::app");
        }

        // Conversation: hardcoding it collapses these four into one value.
        assert_eq!(field_of(selected[0], "conversation"), "conversation-a");
        assert_eq!(field_of(selected[1], "conversation"), "conversation-a");
        assert_eq!(field_of(selected[2], "conversation"), "conversation-b");
        assert_eq!(field_of(selected[3], "conversation"), "conversation-c");

        // Account: matched against the decision's own return, and the two anthropic
        // accounts have to differ or a constant would satisfy this.
        assert_eq!(field_of(selected[0], "account"), a_first.token.email);
        assert_eq!(field_of(selected[1], "account"), a_first.token.email);
        assert_eq!(field_of(selected[2], "account"), b.token.email);
        assert_ne!(
            field_of(selected[2], "account"),
            field_of(selected[0], "account")
        );
        assert_eq!(field_of(selected[3], "account"), "carol@example.com");

        // Provider: two of them, so a constant fails one line or the other.
        assert_eq!(field_of(selected[0], "provider"), "anthropic");
        assert_eq!(field_of(selected[2], "provider"), "anthropic");
        assert_eq!(field_of(selected[3], "provider"), "codex");

        // Outcome: the only field whose value varies without the fixture varying.
        assert_eq!(field_of(selected[0], "affinity"), "rotation");
        assert_eq!(field_of(selected[1], "affinity"), "honored");
        assert_eq!(field_of(selected[2], "affinity"), "rotation");
        assert_eq!(field_of(selected[3], "affinity"), "rotation");
    }

    /// round-robin-rotation AC-1: a `rotation:` entry for a Provider the relay does not serve
    /// is a warning that names it, and the Pools it does serve still take their settings.
    #[tokio::test]
    async fn a_rotation_entry_for_a_provider_the_relay_does_not_serve_is_warned() {
        const GHOST: &str = "no-such-pool-for-rotation";
        let tmp = tempfile::tempdir().expect("tempdir");
        let captured = capture();
        let mut config = test_config(tmp.path().to_path_buf());
        config
            .rotation
            .insert(GHOST.to_string(), crate::config::RotationMode::RoundRobin);
        config
            .rotation
            .insert("codex".to_string(), crate::config::RotationMode::RoundRobin);

        let managers = super::build_account_managers(&config);

        let warned = |provider: &str| {
            captured
                .lock()
                .expect("capture lock")
                .iter()
                .filter(|fields| {
                    field_is(fields, "provider", provider)
                        && fields.iter().any(|(key, value)| {
                            key == "message" && value.contains("rotation names a provider")
                        })
                })
                .count()
        };
        assert_eq!(warned(GHOST), 1, "the unknown provider was not named once");
        assert_eq!(warned("codex"), 0, "a provider the relay serves was warned");
        assert_eq!(
            managers.codex.try_lock().expect("unshared").rotation(),
            crate::config::RotationMode::RoundRobin
        );
        assert_eq!(
            managers.anthropic.try_lock().expect("unshared").rotation(),
            crate::config::RotationMode::Priority
        );
    }

    /// A relay running `config` behind the Local API key [`admin_headers`] presents.
    /// `/admin/reload` reads `config.path` again when it has one.
    fn admin_state(tmp: &std::path::Path, mut config: Config) -> AppState {
        config.api_keys.insert("sk-test".to_string());
        AppState {
            config: Arc::new(config),
            ..test_state(tmp, Arc::new(CapturingUpstream::default()))
        }
    }

    /// The headers of an admin request to a relay [`admin_state`] built.
    fn admin_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer sk-test".parse().expect("header"));
        headers
    }

    /// A response as the client receives it: the status, and the body as raw text, so an
    /// assertion about what the body quotes reads every byte of it.
    async fn received(response: axum::response::Response) -> (StatusCode, String) {
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// `POST /admin/reload` as the client receives it.
    async fn reload(state: AppState) -> (StatusCode, String) {
        received(super::admin_reload(axum::extract::State(state), admin_headers()).await).await
    }

    /// Whether a warn line carries `needle`. Warn, because the relay's default filter keeps it;
    /// any field, so the check holds when the line's wording or field names change.
    fn logged(captured: &Arc<std::sync::Mutex<CapturedFields>>, needle: &str) -> bool {
        captured
            .lock()
            .expect("capture lock")
            .iter()
            .filter(|fields| field_is(fields, "level", "WARN"))
            .flatten()
            .any(|(_, value)| value.contains(needle))
    }

    /// A config that does not load refuses the reload without quoting it: a load error quotes
    /// the value it could not read, and in `config.yaml` that value can be a Local API key or an
    /// upstream token. The relay log, which the operator reads, keeps the whole error.
    #[tokio::test]
    async fn a_config_that_does_not_load_refuses_the_reload_without_quoting_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.yaml");
        let captured = capture();
        // Three ways a value reaches the error: serde quotes a value of the wrong type and an
        // unknown variant, and the `body-limit` check quotes what it could not parse.
        for (secret, text) in [
            ("sk-LEAKCHECK123-list", "api-keys: sk-LEAKCHECK123-list\n"),
            (
                "sk-LEAKCHECK123-limit",
                "api-keys: [sk-test]\nbody-limit: sk-LEAKCHECK123-limit\n",
            ),
            (
                "sk-LEAKCHECK123-mode",
                "api-keys: [sk-test]\nrotation:\n  anthropic: sk-LEAKCHECK123-mode\n",
            ),
        ] {
            std::fs::write(&path, text).expect("write config");
            let mut config = test_config(tmp.path().to_path_buf());
            config.path = Some(path.clone());

            let (status, body) = reload(admin_state(tmp.path(), config)).await;

            assert_eq!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{secret}: {body}"
            );
            assert!(
                !body.contains(secret),
                "the response quotes the file: {body}"
            );
            assert_eq!(
                serde_json::from_str::<Value>(&body).expect("json body")["error"]["message"],
                "failed to reload config: the config file does not load; see the relay log"
            );
            assert!(
                logged(&captured, secret),
                "the log does not carry the load error for {secret}"
            );
        }
    }

    /// A file that loads but drops a configured Provider still serving is refused by naming the
    /// Provider, which is no secret, and nothing the file holds; the log names the Provider too.
    #[tokio::test]
    async fn a_reload_that_drops_a_serving_provider_names_only_the_provider() {
        const GONE: &str = "leakcheck-gone";
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.yaml");
        // It loads, and drops GONE. The Local API key it adds is what a response quoting the
        // file would show.
        std::fs::write(&path, "api-keys: [sk-test, sk-LEAKCHECK123-gone]\n").expect("write config");
        let captured = capture();
        let mut config = test_config(tmp.path().to_path_buf());
        config.path = Some(path);
        config.providers.insert(
            GONE.to_string(),
            crate::config::ConfiguredProvider {
                base_url: "https://leakcheck.example/v1".to_string(),
                models: BTreeMap::new(),
            },
        );

        let (status, body) = reload(admin_state(tmp.path(), config)).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.contains("sk-LEAKCHECK123-gone"), "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("json body")["error"]["message"],
            format!(
                "failed to reload config: providers: {GONE} serves until a restart and is gone \
                 from the config; restart to remove it"
            )
        );
        assert!(logged(&captured, GONE), "the log does not name {GONE}");
    }

    /// An account reload that fails names the Pool and not the cause, which is a path under the
    /// auth directory the config sets; the relay log keeps the cause. Both kinds of Pool: the
    /// built-ins and the configured ones are reloaded in separate loops.
    #[tokio::test]
    async fn a_failed_account_reload_names_the_pool_and_logs_the_cause() {
        const CONFIGURED: &str = "leakcheck-pool";
        let captured = capture();
        for broken in [ProviderId::anthropic(), ProviderId::generic(CONFIGURED)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            // The directory's name stands in for whatever the configured auth-dir path holds.
            let auth = tmp.path().join("sk-LEAKCHECK123-auth");
            std::fs::create_dir_all(&auth).expect("auth dir");
            let mut state = admin_state(&auth, test_config(auth.clone()));
            Arc::get_mut(&mut state.account_managers)
                .expect("unshared")
                .generic
                .insert(
                    CONFIGURED.to_string(),
                    tokio::sync::Mutex::new(manager(&auth, ProviderId::generic(CONFIGURED))),
                );
            // A file where the Pool's directory belongs cannot be listed.
            std::fs::write(auth.join(broken.storage_dir()), "").expect("block the pool");

            let (status, body) = reload(state).await;

            assert_eq!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{broken}: {body}"
            );
            assert!(!body.contains("sk-LEAKCHECK123-auth"), "{body}");
            assert_eq!(
                serde_json::from_str::<Value>(&body).expect("json body")["error"]["message"],
                format!(
                    "failed to reload accounts: {broken}'s credentials could not be read; see the \
                     relay log"
                )
            );
            assert!(
                logged(&captured, &auth.display().to_string()),
                "the log does not carry the cause for {broken}"
            );
        }
    }

    /// A disable that fails on disk names the account and not the cause, which names paths under
    /// the auth directory the config sets; the relay log keeps the cause.
    #[tokio::test]
    async fn a_failed_toggle_names_the_account_and_logs_the_cause() {
        const ACCOUNT: &str = "toggle-leak@example.com";
        let captured = capture();
        let tmp = tempfile::tempdir().expect("tempdir");
        // The directory's name stands in for whatever the configured auth-dir path holds.
        let auth = tmp.path().join("sk-LEAKCHECK123-toggle");
        save_token(
            &auth,
            &token(ACCOUNT, "anthropic-access-toggle", "2030-01-01T00:00:00Z"),
        )
        .expect("save the account");
        let state = admin_state(&auth, test_config(auth.clone()));
        // The Pool has loaded the account. A file where its directory was fails the disable, for
        // root too, which a read-only directory would not.
        let pool_dir = auth.join(ProviderId::anthropic().storage_dir());
        std::fs::remove_dir_all(&pool_dir).expect("remove the pool's directory");
        std::fs::write(&pool_dir, "").expect("block the pool");
        let request = axum::body::Bytes::from(
            json!({"account": ACCOUNT, "provider": "anthropic"}).to_string(),
        );

        let (status, body) = received(
            super::admin_disable(axum::extract::State(state), admin_headers(), request).await,
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.contains("sk-LEAKCHECK123-toggle"), "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("json body")["error"]["message"],
            format!("failed to rename {ACCOUNT}'s credential; see the relay log")
        );
        assert!(
            logged(&captured, &auth.display().to_string()),
            "the log does not carry the cause"
        );
    }

    /// The `"cacheable prefix"` line says what this request's opening hashed to; the
    /// `"upstream usage"` line says what the upstream billed for it. Together they settle the
    /// one question a cache miss leaves open — did the request change, or did the upstream
    /// drop the cache — and neither line had a test, so a field could be swapped or dropped
    /// with nothing to notice.
    ///
    /// Both lines are about this test's own request: the fixture reports a cache read it
    /// chooses, and the two requests share an opening while the second grows a turn, which is
    /// the shape the fingerprint exists to survive.
    #[tokio::test]
    async fn the_request_log_carries_the_cacheable_prefix_and_the_cache_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "prefix-log@example.com",
                "anthropic-access-prefix-log",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save the log test's account");
        let state = test_state(
            tmp.path(),
            Arc::new(ReportingUpstream {
                input: 11,
                cache_read: 4096,
            }),
        );

        // A named session, because the capture is shared with every other test in the
        // process and the name is what makes these events attributable. A nameless
        // conversation logs `prefix:<hash>` as its own name, which is the value under test
        // and so cannot also be the filter.
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-session-id",
            "prefix-log-conversation".parse().expect("header value"),
        );
        let opening = json!({
            "model": "claude-sonnet-4-6",
            "system": "SYS",
            "messages": [
                {"role": "user", "content": "one"},
                {"role": "assistant", "content": "two"},
            ],
        });
        let mut grown = opening.clone();
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "user", "content": "three"}));

        let captured = capture();
        for body in [&opening, &grown] {
            let response =
                route_provider_request(&state, &headers, body, RequestRoute::Messages).await;
            assert_eq!(response.status(), StatusCode::OK);
        }

        let events = captured.lock().expect("capture lock");
        let prefixes = lines_named(
            &events,
            "cacheable prefix",
            "conversation",
            "prefix-log-conversation",
        );
        assert_eq!(prefixes.len(), 2, "one line per request: {events:?}");

        // The fingerprint is the point of the line: one opening, so one value, while the
        // turn count moves under it. A constant, a per-request value and a count that never
        // grows each fail one of these.
        let prefix = field_of(prefixes[0], "prefix");
        assert_eq!(
            prefix.len(),
            64,
            "a sha256 in hex, not a Debug of one: {prefix}"
        );
        assert!(prefix.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(prefix, field_of(prefixes[1], "prefix"));
        // Against the bytes this request was handed, not against stability alone: a
        // constant of the right shape satisfies every other assertion here.
        assert_eq!(
            prefix,
            cacheable_prefix_fingerprint(&opening, RequestRoute::Messages),
            "the line printed something other than this request's fingerprint"
        );
        assert_eq!(field_of(prefixes[0], "messages"), "2");
        assert_eq!(field_of(prefixes[1], "messages"), "3");
        assert_eq!(field_of(prefixes[0], "provider"), "anthropic");
        assert_eq!(field_of(prefixes[0], "model"), "claude-sonnet-4-6");
        assert_eq!(field_of(prefixes[0], "route"), "Messages");

        let usage = lines_named(
            &events,
            "upstream usage",
            "account",
            "prefix-log@example.com",
        );
        assert_eq!(usage.len(), 2, "one line per success: {events:?}");
        for line in usage {
            assert_eq!(field_of(line, "cache_read"), "4096");
            assert_eq!(field_of(line, "input"), "11");
            assert_eq!(field_of(line, "output"), "7");
            assert_eq!(field_of(line, "provider"), "anthropic");
            assert_eq!(field_of(line, "model"), "claude-sonnet-4-6");
        }
    }

    #[test]
    fn codex_requests_never_send_local_prefix_hashes() {
        let mut request = UpstreamRequest {
            body: json!({}),
            request_headers: BTreeMap::new(),
            account: generic_account("fixture"),
            config: Arc::new(test_config(std::path::PathBuf::new())),
            conversation: "prefix:local-only".into(),
            threading: super::Threading::Plain,
        };
        for session in [None, Some("  "), Some("pi-session")] {
            if let Some(id) = session {
                request
                    .request_headers
                    .insert("x-session-id".into(), id.into());
            }
            for stream in [false, true] {
                let headers = request.codex_response_headers(stream);
                let expected = session.filter(|id| !id.trim().is_empty());
                for name in ["session-id", "x-client-request-id"] {
                    assert_eq!(headers.get(name).map(String::as_str), expected);
                }
            }
        }
    }

    /// An account for a configured (static-key) provider, as the fetch sees it.
    fn generic_account(name: &str) -> AvailableAccount {
        let provider = ProviderId::generic(name);
        AvailableAccount {
            token: TokenData {
                access_token: "gsk-test".to_string(),
                refresh_token: String::new(),
                email: format!("key-{name}"),
                expires_at: String::new(),
                account_uuid: String::new(),
                provider: provider.clone(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
            device_id: "device".to_string(),
            account_uuid: String::new(),
            provider,
            chatgpt_account_id: None,
        }
    }

    /// The invariant the per-provider modality claims rest on: the **provider decides the claim**,
    /// and the thing that carries the provider is `account.provider` at the fetch that ships.
    ///
    /// A test over `parse_openai` cannot see a wrong argument at that call site — hard-coding
    /// `ProviderId::generic("commandcode")` there leaves the whole suite green — so this drives the
    /// real `HttpUpstreamClient` against a local endpoint serving one commandcode-shaped body, and
    /// asks about the same bare id twice. Only `account.provider` differs between the two answers,
    /// so a constant substituted at the call site fails here.
    #[tokio::test]
    async fn the_fetch_asks_each_provider_for_its_own_modality_claims() {
        // The shape the live endpoint serves: ids and context_length, no modalities.
        let body = json!({"data": [
            {"id": "deepseek/deepseek-v4-flash", "context_length": 1_000_000},
            {"id": "deepseek/deepseek-v4.1-flash", "context_length": 1_000_000},
        ]});
        let addr = serve_models(body).await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(tmp.path().to_path_buf());
        for name in ["commandcode", "openrouter"] {
            config.providers.insert(
                name.to_string(),
                crate::config::ConfiguredProvider {
                    base_url: format!("http://{addr}/v1"),
                    models: std::collections::BTreeMap::new(),
                },
            );
        }
        let config = Arc::new(config);
        let client = super::HttpUpstreamClient::default();

        let fetch_for = |provider: &'static str| {
            let config = Arc::clone(&config);
            let client = client.clone();
            async move {
                client
                    .fetch_models(ProviderKind::Generic, generic_account(provider), config)
                    .await
                    .expect("the local endpoint answers")
            }
        };
        let claims = |fetched: &crate::models::FetchedModels, id: &str| {
            fetched
                .metadata
                .get(id)
                .and_then(|meta| meta.input_modalities.clone())
        };

        // One body, two providers, two answers: commandcode reads images for this id, OpenRouter
        // answers `404 No endpoints found that support image input`.
        let from_commandcode = fetch_for("commandcode").await;
        assert_eq!(
            claims(&from_commandcode, "deepseek/deepseek-v4-flash"),
            Some(vec!["text".to_string(), "image".to_string()]),
            "the fetch did not carry commandcode's own claim"
        );
        let from_openrouter = fetch_for("openrouter").await;
        assert_eq!(
            claims(&from_openrouter, "deepseek/deepseek-v4-flash"),
            Some(vec!["text".to_string()]),
            "the fetch carried another provider's claim"
        );
        // Measured on both, so the claim is not provider-scoped.
        for fetched in [&from_commandcode, &from_openrouter] {
            assert_eq!(
                claims(fetched, "deepseek/deepseek-v4.1-flash"),
                Some(vec!["text".to_string(), "image".to_string()])
            );
        }
    }

    /// A local upstream answering `GET /v1/models` with `body`.
    async fn serve_models(body: Value) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/v1/models",
                axum::routing::get(move || {
                    let served = body.clone();
                    async move { axum::Json(served) }
                }),
            );
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    /// The operator's `models:` reaches the ranking only through `HttpUpstreamClient::fetch_models`, so the test
    /// drives the real `HttpUpstreamClient`: a statement for one provider must not leak onto
    /// another reading the same body.
    #[tokio::test]
    async fn the_fetch_ranks_each_providers_own_stated_models() {
        let addr = serve_models(json!({"data": [
            {"id": "Qwen3.8-27B-Uncensored-MLX", "max_model_len": 128_000},
        ]}))
        .await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(tmp.path().to_path_buf());
        for (name, reasoning) in [("omlx", Some(true)), ("other", None)] {
            let stated = reasoning.map(|reasoning| crate::config::ConfiguredModel {
                reasoning: Some(reasoning),
                ..crate::config::ConfiguredModel::default()
            });
            config.providers.insert(
                name.to_string(),
                crate::config::ConfiguredProvider {
                    base_url: format!("http://{addr}/v1"),
                    models: stated
                        .map(|model| ("Qwen3.8-27B-Uncensored-MLX".to_string(), model))
                        .into_iter()
                        .collect(),
                },
            );
        }
        let config = Arc::new(config);
        let client = super::HttpUpstreamClient::default();

        let mut reasoning = Vec::new();
        for name in ["omlx", "other"] {
            let fetched = client
                .fetch_models(
                    ProviderKind::Generic,
                    generic_account(name),
                    Arc::clone(&config),
                )
                .await
                .expect("the local upstream answers");
            let qwen = &fetched.metadata["Qwen3.8-27B-Uncensored-MLX"];
            assert_eq!(qwen.context_window, Some(128_000));
            reasoning.push(qwen.reasoning);
        }
        assert_eq!(reasoning, [Some(true), None]);
    }

    /// A local chat-completions upstream that records the requested session header each chat
    /// carried, and answers plain or streamed as the body asks.
    async fn serve_chat(
        session_header: &'static str,
    ) -> (std::net::SocketAddr, Arc<Mutex<Vec<Option<String>>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&sessions);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(
                move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().expect("sessions lock").push(
                            headers
                                .get(session_header)
                                .and_then(|value| value.to_str().ok())
                                .map(ToOwned::to_owned),
                        );
                        if body["stream"] == true {
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from(
                                    "data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\ndata: [DONE]\n\n",
                                ))
                                .expect("event stream")
                        } else {
                            axum::response::IntoResponse::into_response(axum::Json(json!({
                                "choices": [{
                                    "index": 0,
                                    "message": {"role": "assistant", "content": "pong"},
                                    "finish_reason": "stop"
                                }]
                            })))
                        }
                    }
                },
            ),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, sessions)
    }

    /// `OpenCode` Go refuses a chat that names no session, so a chat to an `opencode.ai` host
    /// names its conversation in `x-opencode-session`: one value on every turn, plain or
    /// streamed, another for another conversation, and a valid header value whatever the key
    /// holds. No other configured endpoint is sent the header. Both hosts resolve to one
    /// loopback upstream, so the host in the base URL is all that differs.
    #[tokio::test]
    async fn only_an_opencode_host_is_told_the_conversation() {
        use futures_util::TryStreamExt as _;

        let (addr, sessions) = serve_chat("x-opencode-session").await;
        let client = super::HttpUpstreamClient {
            client: reqwest::Client::builder()
                .resolve("opencode.ai", addr)
                .resolve("openrouter.ai", addr)
                .build()
                .expect("an HTTP client"),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(tmp.path().to_path_buf());
        for (name, host) in [("opencode", "opencode.ai"), ("openrouter", "openrouter.ai")] {
            config.providers.insert(
                name.to_string(),
                crate::config::ConfiguredProvider {
                    base_url: format!("http://{host}:{}/v1", addr.port()),
                    models: BTreeMap::new(),
                },
            );
        }
        let config = Arc::new(config);
        let chat = |name: &str, stream: bool, conversation: &str| UpstreamRequest {
            body: json!({
                "model": "m",
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            request_headers: BTreeMap::new(),
            account: generic_account(name),
            config: Arc::clone(&config),
            conversation: conversation.to_string(),
            threading: super::Threading::Plain,
        };

        client
            .generic_chat(chat("opencode", false, "conversation-a"))
            .await
            .expect("a plain chat");
        let streamed = client
            .generic_chat_stream(chat("opencode", true, "conversation-a"))
            .await
            .expect("a streamed chat");
        streamed
            .body
            .try_collect::<Vec<_>>()
            .await
            .expect("the streamed body");
        client
            .generic_chat(chat("opencode", false, "conversation-b"))
            .await
            .expect("another conversation");
        // A line break is no header value: sent as the key holds it, the request would fail
        // before it left the relay.
        client
            .generic_chat(chat("opencode", false, "turn\n1"))
            .await
            .expect("a key holding a line break");
        client
            .generic_chat(chat("openrouter", false, "conversation-a"))
            .await
            .expect("a chat elsewhere");

        let sessions = sessions.lock().expect("sessions lock").clone();
        let [a, a_streamed, b, line_break, elsewhere] = sessions.as_slice() else {
            panic!(
                "the upstream saw {} chats, not 5: {sessions:?}",
                sessions.len()
            );
        };
        let a = a.as_deref().expect("the opencode.ai chat named no session");
        assert_eq!(
            a_streamed.as_deref(),
            Some(a),
            "one conversation, two sessions"
        );
        assert!(
            b.as_deref().is_some_and(|b| b != a),
            "two conversations, one session: {b:?}"
        );
        assert!(
            line_break
                .as_deref()
                .is_some_and(|key| key != a && Some(key) != b.as_deref()),
            "{line_break:?}"
        );
        assert_eq!(
            elsewhere, &None,
            "an endpoint off opencode.ai was told the conversation"
        );
    }

    #[tokio::test]
    async fn commandcode_receives_the_same_session_on_plain_and_streamed_chats() {
        use futures_util::TryStreamExt as _;

        let (addr, sessions) = serve_chat("commandcode-session-id").await;
        let client = super::HttpUpstreamClient {
            client: reqwest::Client::builder()
                .no_proxy()
                .resolve("api.commandcode.ai", addr)
                .resolve("openrouter.ai", addr)
                .build()
                .expect("an HTTP client"),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(tmp.path().to_path_buf());
        for (name, host) in [
            ("commandcode", "api.commandcode.ai"),
            ("openrouter", "openrouter.ai"),
        ] {
            config.providers.insert(
                name.to_string(),
                crate::config::ConfiguredProvider {
                    base_url: format!("http://{host}:{}/v1", addr.port()),
                    models: BTreeMap::new(),
                },
            );
        }
        let config = Arc::new(config);
        let chat = |name: &str, stream: bool, conversation: &str| UpstreamRequest {
            body: json!({
                "model": "m",
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            request_headers: BTreeMap::new(),
            account: generic_account(name),
            config: Arc::clone(&config),
            conversation: conversation.to_string(),
            threading: super::Threading::Plain,
        };
        client
            .generic_chat(chat("commandcode", false, "session-a"))
            .await
            .expect("plain chat");
        let streamed = client
            .generic_chat_stream(chat("commandcode", true, "session-a"))
            .await
            .expect("streamed chat");
        streamed
            .body
            .try_collect::<Vec<_>>()
            .await
            .expect("stream body");
        client
            .generic_chat(chat("commandcode", false, "session-b"))
            .await
            .expect("another conversation");
        client
            .generic_chat(chat("openrouter", false, "session-a"))
            .await
            .expect("unrelated upstream");
        assert_eq!(
            *sessions.lock().expect("sessions lock"),
            [
                Some("session-a".to_string()),
                Some("session-a".to_string()),
                Some("session-b".to_string()),
                None,
            ]
        );
    }

    fn test_config(auth_dir: std::path::PathBuf) -> Config {
        Config {
            host: String::new(),
            port: 8317,
            auth_dir,
            api_keys: std::collections::HashSet::new(),
            body_limit: BodyLimit::Unlimited,
            cloaking: CloakingConfig {
                cli_version: "2.1.88".to_string(),
                entrypoint: "cli".to_string(),
                codex: std::collections::BTreeMap::new(),
                message_threads: true,
            },
            timeouts: TimeoutConfig {
                messages_ms: 120_000,
                stream_messages_ms: 600_000,
                count_tokens_ms: 30_000,
            },
            stats_enabled: true,
            debug: DebugMode::Off,
            providers: std::collections::BTreeMap::new(),
            quota: QuotaConfig {
                poll: false,
                poll_minutes: 15,
            },
            rotation: BTreeMap::default(),
            codex_routing: None,
            priority: BTreeMap::default(),
            allow: BTreeMap::default(),
            path: None,
        }
    }

    fn manager(auth_dir: &std::path::Path, provider: ProviderId) -> AccountManager {
        let mut manager = AccountManager::new(
            auth_dir.to_path_buf(),
            provider,
            std::collections::BTreeMap::new(),
            crate::config::RotationMode::Priority,
            |_refresh_token| {
                Box::pin(async {
                    bail!("unused refresh");
                }) as Pin<Box<dyn Future<Output = Result<TokenData>> + Send>>
            },
            RefreshPolicy::default(),
        );
        let _ = manager.load();
        manager
    }

    fn test_state(tmp: &std::path::Path, upstream: Arc<dyn UpstreamClient>) -> AppState {
        let config = Arc::new(test_config(tmp.to_path_buf()));
        AppState {
            threads: Arc::new(crate::threads::ThreadLedger::default()),
            cloaking: Arc::new(StdRwLock::new(super::Cloaking::new(
                &config,
                crate::cloaking_versions::CliVersions::default(),
            ))),
            config,
            body_limit: BodyLimit::Unlimited,
            upstream,
            account_managers: Arc::new(AccountManagers {
                anthropic: tokio::sync::Mutex::new(manager(tmp, ProviderId::anthropic())),
                codex: tokio::sync::Mutex::new(manager(tmp, ProviderId::codex())),
                grok: tokio::sync::Mutex::new(manager(tmp, ProviderId::grok())),
                antigravity: tokio::sync::Mutex::new(manager(tmp, ProviderId::antigravity())),
                generic: std::collections::BTreeMap::new(),
            }),
            rate_limit_buckets: Arc::new(Mutex::new(std::collections::BTreeMap::<
                String,
                RateLimitBucket,
            >::new())),
            catalog: Arc::new(StdRwLock::new(ModelCatalog::default())),
            started_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn cancelling_a_stream_waiting_to_record_still_counts_one_refusal() {
        use futures_util::StreamExt;

        for event in ["message_stop", "message_start"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let token = token("a@example.com", "a", "2099-01-01T00:00:00Z");
            save_token(tmp.path(), &token).expect("save token");
            let state = test_state(tmp.path(), Arc::new(CapturingUpstream::default()));
            let pool = &state.account_managers.anthropic;
            let account = pool.lock().await.account(&token.email).expect("account");
            let accounting = super::stream_accounting(
                &state,
                token.provider.clone(),
                &account,
                StatusCode::OK,
                None,
                None,
                "model",
            )
            .await;
            let frame = axum::body::Bytes::from(format!("event: {event}\ndata: {{}}\n\n"));
            let mut stream = super::transformed_sse_stream(
                Box::pin(futures_util::stream::iter([Ok(frame)])),
                token.provider,
                RequestRoute::Messages,
                "model".into(),
                1,
                accounting,
                Arc::new(BTreeMap::new()),
            );
            stream.next().await.expect("frame").expect("ok");
            // The input is exhausted: only the success or failure recorder can block.
            let guard = pool.lock().await;
            assert!(futures_util::poll!(stream.next()).is_pending());
            drop(stream);
            tokio::task::yield_now().await;
            drop(guard);
            let snapshot = &pool.lock().await.snapshots()[0];
            assert_eq!(snapshot["totalRequests"], 1, "{event}");
            assert_eq!(snapshot["totalFailures"], 1, "{event}");
            assert_eq!(snapshot["available"], true, "{event}");
        }
    }

    #[tokio::test]
    async fn refresh_keeps_the_last_good_catalog_when_a_fetch_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(
            tmp.path(),
            &token(
                "alice@example.com",
                "anthropic-access",
                "2030-01-01T00:00:00Z",
            ),
        )
        .expect("save anthropic token");
        save_token(
            tmp.path(),
            &TokenData {
                access_token: "codex-access".to_string(),
                refresh_token: "codex-refresh".to_string(),
                email: "bob@example.com".to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: "acct-codex".to_string(),
                provider: ProviderId::codex(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
        )
        .expect("save codex token");
        let upstream = Arc::new(CapturingUpstream::default());
        let state = test_state(tmp.path(), upstream.clone());

        // Seed a known-good catalog, then force every upstream fetch to fail.
        {
            let mut catalog = state.catalog.write().expect("catalog lock");
            catalog.set_direct(
                ProviderKind::Anthropic,
                FetchedModels::new(vec!["claude-opus-5".into()]),
            );
            catalog.set_direct(
                ProviderKind::Codex,
                FetchedModels::new(vec!["gpt-5.5".into()]),
            );
        }
        upstream
            .fetch_fails
            .store(true, std::sync::atomic::Ordering::Relaxed);

        refresh_model_catalog(&state).await;

        // A failed refresh keeps the last-good set instead of wiping it.
        let advertised: Vec<String> = state
            .catalog
            .read()
            .expect("catalog lock")
            .advertised()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert!(advertised.contains(&"anthropic/claude-opus-5".to_string()));
        assert!(advertised.contains(&"codex/gpt-5.5".to_string()));
    }

    #[test]
    fn usage_from_response_reads_openai_chat_details() {
        let usage = super::usage_from_response(&json!({
            "usage": {
                "prompt_tokens": 89,
                "completion_tokens": 26,
                "prompt_tokens_details": {"cached_tokens": 7},
                "completion_tokens_details": {"reasoning_tokens": 23}
            }
        }))
        .expect("usage");
        assert_eq!(usage.input_tokens, 89);
        assert_eq!(usage.output_tokens, 26);
        assert_eq!(usage.cache_read_input_tokens, 7);
        assert_eq!(usage.reasoning_output_tokens, 23);
    }

    #[test]
    fn usage_from_response_reads_anthropic_thinking_tokens() {
        // With the thinking-token-count beta, Anthropic reports thinking
        // inside output_tokens_details; it feeds the reasoning counter.
        let usage = super::usage_from_response(&json!({
            "usage": {
                "input_tokens": 64,
                "output_tokens": 229,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
                "output_tokens_details": {"thinking_tokens": 145}
            }
        }))
        .expect("usage");
        assert_eq!(usage.output_tokens, 229);
        assert_eq!(usage.reasoning_output_tokens, 145);
    }

    #[test]
    fn usage_from_response_splits_cache_writes_by_ttl() {
        // A 1h write costs 2x base input against 1.25x for 5m (ADR-0018),
        // so the total alone cannot say what a cache write was worth.
        // Anthropic breaks it down in `cache_creation`; keep the 1h half.
        let usage = super::usage_from_response(&json!({
            "usage": {
                "input_tokens": 12,
                "output_tokens": 5,
                "cache_creation_input_tokens": 10416,
                "cache_read_input_tokens": 0,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 0,
                    "ephemeral_1h_input_tokens": 10416
                }
            }
        }))
        .expect("usage");
        assert_eq!(usage.cache_creation_input_tokens, 10416);
        assert_eq!(usage.cache_creation_1h_input_tokens, 10416);
    }

    #[test]
    fn usage_without_a_cache_creation_breakdown_reports_no_long_write() {
        // Every other dialect, and Anthropic before the 1h TTL: the total
        // stands and the 1h half is zero, never a guess at the split.
        let usage = super::usage_from_response(&json!({
            "usage": {
                "input_tokens": 12,
                "output_tokens": 5,
                "cache_creation_input_tokens": 704,
                "cache_read_input_tokens": 0
            }
        }))
        .expect("usage");
        assert_eq!(usage.cache_creation_input_tokens, 704);
        assert_eq!(usage.cache_creation_1h_input_tokens, 0);
    }

    #[test]
    fn anthropic_stream_usage_splits_cache_writes_by_ttl() {
        // The streamed shape carries the same breakdown on message_start.
        let mut usage = crate::types::UsageData::default();
        let mut completed = false;
        super::update_anthropic_stream_usage(
            "message_start",
            &json!({"message": {"usage": {
                "input_tokens": 9,
                "cache_creation_input_tokens": 7216,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 216,
                    "ephemeral_1h_input_tokens": 7000
                }
            }}}),
            &mut usage,
            &mut completed,
        );
        assert_eq!(usage.cache_creation_input_tokens, 7216);
        assert_eq!(usage.cache_creation_1h_input_tokens, 7000);
    }

    #[test]
    fn anthropic_stream_usage_reads_thinking_tokens_from_message_delta() {
        let mut usage = crate::types::UsageData::default();
        let mut completed = false;
        super::update_anthropic_stream_usage(
            "message_delta",
            &json!({"usage": {"output_tokens": 72, "output_tokens_details": {"thinking_tokens": 58}}}),
            &mut usage,
            &mut completed,
        );
        assert_eq!(usage.output_tokens, 72);
        assert_eq!(usage.reasoning_output_tokens, 58);
    }

    #[test]
    fn a_blank_session_header_is_not_a_name() {
        // Found by adversarial review after this change had already landed. A client that
        // sends the header with nothing after it collapsed every one of its conversations
        // onto the key `""`, so one failover moved all of them at once — the same
        // blast-radius bug the whole change exists to fix, on the only path that had not
        // been checked. The body's `prompt_cache_key` already rejected empty.
        let left = chat_turn(&["left opening"], None);
        let right = chat_turn(&["right opening"], None);
        for blank in ["", "   "] {
            let mut headers = HeaderMap::new();
            headers.insert("x-session-id", blank.parse().expect("header value"));
            let left_key = key_for(&headers, &left);
            let right_key = key_for(&headers, &right);
            assert!(
                left_key.starts_with("prefix:"),
                "a blank x-session-id ({blank:?}) was used as an affinity key: {left_key:?}"
            );
            assert_ne!(
                left_key, right_key,
                "two conversations sending a blank x-session-id ({blank:?}) shared one key"
            );
        }
    }

    #[test]
    fn an_empty_high_priority_header_does_not_mask_a_real_lower_priority_one() {
        // The blank check is per candidate, not after the fallback. Filtering the result
        // of `or_else` would have thrown away a perfectly good `x-session-id` because a
        // higher-priority header happened to be present with an empty value.
        let body = chat_turn(&["one"], None);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-code-session-id",
            "".parse().expect("header value"),
        );
        headers.insert("x-session-id", "sess-real".parse().expect("header value"));
        assert_eq!(key_for(&headers, &body), "sess-real");
    }

    #[test]
    fn a_responses_body_that_carries_messages_is_not_a_blank_window() {
        // The handler accepts either field (`input` or `messages`) and Translation reads
        // `input` with `messages` as the fallback, so a Messages-shaped body is served on
        // /v1/responses. Reading only `input` here left its window empty, which collapsed
        // every such conversation onto hash({system,tools,model}) — the exact bug this key
        // exists to remove, still live on a third route.
        let left = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "left opening"}],
        });
        let right = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "right opening"}],
        });
        assert_ne!(
            conversation_key(&HeaderMap::new(), &left, RequestRoute::Responses),
            conversation_key(&HeaderMap::new(), &right, RequestRoute::Responses),
            "two Responses conversations carrying `messages` shared one key"
        );

        // `input` still wins when both are present, matching `responses_to_anthropic`.
        let with_input = json!({
            "model": "claude-sonnet-4-6",
            "input": [{"role": "user", "content": "right opening"}],
            "messages": [{"role": "user", "content": "ignored"}],
        });
        assert_eq!(
            conversation_key(&HeaderMap::new(), &with_input, RequestRoute::Responses),
            conversation_key(&HeaderMap::new(), &right, RequestRoute::Responses)
        );
    }

    #[test]
    fn does_not_retry_locally_generated_not_implemented() {
        // 501 is pengepul's own deterministic "unsupported route" response, never a
        // transient upstream signal, so retrying it just re-generates the same error.
        assert!(!super::should_retry_upstream_status(
            StatusCode::NOT_IMPLEMENTED
        ));
        assert!(super::should_retry_upstream_status(
            StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(super::should_retry_upstream_status(
            StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert!(super::should_retry_upstream_status(StatusCode::BAD_GATEWAY));
        assert!(!super::should_retry_upstream_status(StatusCode::OK));
    }

    /// A Chat Completions conversation, as pi sends one: model and tools held
    /// constant, messages growing by append.
    fn chat_turn(turns: &[&str], cache_key: Option<&str>) -> Value {
        let messages = turns
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let role = if index % 2 == 0 { "user" } else { "assistant" };
                json!({"role": role, "content": text})
            })
            .collect::<Vec<_>>();
        let mut body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": messages,
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
        });
        if let Some(key) = cache_key {
            body["prompt_cache_key"] = json!(key);
        }
        body
    }

    #[test]
    fn commandcode_accepts_pi_and_other_session_headers() {
        let body = chat_turn(&["one"], Some("body-cache-key"));
        for name in [
            "CommandCode-Session-Id",
            "x-claude-code-session-id",
            "session-id",
            "session_id",
            "x-session-affinity",
            "x-deepseek-harness-session-id",
            "agent-session-id",
            "x-session-id",
        ] {
            let mut headers = HeaderMap::new();
            // HeaderMap normalizes names; parse dynamic names so mixed case is accepted.
            headers.insert(
                name.parse::<axum::http::HeaderName>().expect("header name"),
                "session-a".parse().expect("header value"),
            );
            assert_eq!(
                super::commandcode_session(&headers, &body).as_deref(),
                Some("session-a"),
                "{name}"
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert("commandcode-session-id", "canonical".parse().unwrap());
        headers.insert("x-session-id", "other".parse().unwrap());
        assert_eq!(
            super::commandcode_session(&headers, &body).as_deref(),
            Some("canonical")
        );
        headers.insert("commandcode-session-id", "".parse().unwrap());
        assert_eq!(
            super::commandcode_session(&headers, &body).as_deref(),
            Some("other")
        );
    }

    #[test]
    fn commandcode_requires_an_explicit_valid_session() {
        let headers = HeaderMap::new();
        assert_eq!(
            super::commandcode_session(&headers, &chat_turn(&["one"], None)),
            None
        );
        for id in ["", " ", "line\nbreak", "é"] {
            assert_eq!(
                super::commandcode_session(&headers, &json!({"session_id": id})),
                None
            );
        }
        for field in ["session_id", "sessionId", "prompt_cache_key"] {
            let body = json!({(field): "from-body"});
            assert_eq!(
                super::commandcode_session(&headers, &body).as_deref(),
                Some("from-body")
            );
        }
        let max = "a".repeat(256);
        assert_eq!(
            super::commandcode_session(&headers, &json!({"session_id": max})).as_deref(),
            Some(max.as_str())
        );
        assert_eq!(
            super::commandcode_session(&headers, &json!({"session_id": "a".repeat(257)})),
            None
        );
    }

    fn key_for(headers: &HeaderMap, body: &Value) -> String {
        conversation_key(headers, body, RequestRoute::Chat)
    }

    /// A Chat Completions body with explicit roles: `(role, content)` pairs, then a
    /// final user turn. pi's shape is a large `developer` message first, so roles
    /// matter here and cannot be inferred from position.
    fn chat_body(opening: &[(&str, &str)], turn: &str) -> Value {
        let mut messages: Vec<Value> = opening
            .iter()
            .map(|(role, content)| json!({"role": role, "content": content}))
            .collect();
        messages.push(json!({"role": "user", "content": turn}));
        json!({
            "model": "deepseek-v4.1-flash",
            "messages": messages,
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
        })
    }

    #[test]
    fn prompt_cache_key_names_the_same_conversation_as_a_session_header() {
        // An OpenAI-dialect client can send no session header at all; pi sends
        // the session id as prompt_cache_key. The two spellings of one session
        // must land on one affinity key, or a client that switches between them
        // rotates accounts mid-conversation.
        let body = chat_turn(&["one"], Some("sess-1"));
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "sess-1".parse().expect("header value"));
        assert_eq!(key_for(&headers, &body), "sess-1");
        assert_eq!(key_for(&HeaderMap::new(), &body), "sess-1");

        // And a body that names its cache key keeps that name whatever the message
        // list does, so a client-driven identity is stable as the conversation grows.
        let grown = chat_turn(&["one", "two", "three"], Some("sess-1"));
        assert_eq!(key_for(&HeaderMap::new(), &grown), "sess-1");
    }

    #[test]
    fn a_named_session_outranks_prompt_cache_key() {
        let body = chat_turn(&["one"], Some("from-body"));
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "from-header".parse().expect("header value"));
        assert_eq!(key_for(&headers, &body), "from-header");

        headers.insert(
            "x-claude-code-session-id",
            "from-claude-code".parse().expect("header value"),
        );
        assert_eq!(key_for(&headers, &body), "from-claude-code");
    }

    #[test]
    fn an_empty_prompt_cache_key_falls_through_to_the_prefix() {
        // pi emits `prompt_cache_key: ""` when a session names no id. Believing
        // it would put every such session on one affinity key, so an empty value
        // is not a name.
        let body = chat_turn(&["one"], Some(""));
        assert!(key_for(&HeaderMap::new(), &body).starts_with("prefix:"));
    }

    #[test]
    fn one_conversation_keeps_its_key_as_messages_are_appended() {
        // pi's real shape, and the case an aggregate byte window gets wrong: a
        // developer message plus a first user turn, well under any byte bound, then
        // the conversation grows. A window that reads the growing tail re-keys the
        // conversation on every single turn, and a re-keyed conversation is handed
        // to whatever Rotation picks -- the bug this whole change exists to fix.
        let opening = chat_body(
            &[
                ("developer", "a short stable opening"),
                ("user", "the first turn"),
            ],
            "the second turn",
        );
        let mut grown = opening.clone();
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "assistant", "content": "an answer"}));
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "user", "content": "a third turn"}));
        assert_eq!(
            key_for(&HeaderMap::new(), &opening),
            key_for(&HeaderMap::new(), &grown),
            "a short conversation re-keyed itself as it grew"
        );
    }

    #[test]
    fn the_prefix_log_hashes_what_the_fallback_key_hashes() {
        // Two spellings of one claim, so they cannot drift: the value the log prints is the
        // value `conversation_key` hashes when a client names no session. A second
        // definition would let the log keep printing one hash while Rotation keyed on
        // another, which is exactly the misreading this line exists to prevent.
        let body = chat_turn(&["opening-a", "opening-b", "tail"], None);
        assert_eq!(
            key_for(&HeaderMap::new(), &body),
            format!(
                "prefix:{}",
                cacheable_prefix_fingerprint(&body, RequestRoute::Chat)
            )
        );
    }

    #[test]
    fn the_prefix_fingerprint_holds_while_the_tail_grows_and_moves_with_the_opening() {
        // The two halves of what the line can prove. A growing tail must leave it alone —
        // otherwise every turn prints a new hash and a cache miss can never be attributed —
        // and a rewritten opening must move it, or a request whose head changed would read
        // as an upstream that dropped its cache.
        let opening = chat_body(
            &[
                ("developer", "a stable opening"),
                ("user", "the first turn"),
            ],
            "the second turn",
        );
        let mut grown = opening.clone();
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "assistant", "content": "an answer"}));
        assert_eq!(
            cacheable_prefix_fingerprint(&opening, RequestRoute::Chat),
            cacheable_prefix_fingerprint(&grown, RequestRoute::Chat),
            "the fingerprint moved as the tail was appended"
        );

        // A rewritten *tail* also leaves it alone, and that is a stated limit rather than a
        // bug: the window reads a fixed opening, so this line can rule the relay out and can
        // never rule it in. Pinned so a later window change has to re-argue it.
        let mut retailed = opening.clone();
        retailed["messages"][2] = json!({"role": "user", "content": "a rewritten second turn"});
        assert_eq!(
            cacheable_prefix_fingerprint(&opening, RequestRoute::Chat),
            cacheable_prefix_fingerprint(&retailed, RequestRoute::Chat),
            "the fingerprint is reading past its opening window"
        );

        let rewritten_opening = chat_body(
            &[
                ("developer", "a rewritten opening"),
                ("user", "the first turn"),
            ],
            "the second turn",
        );
        assert_ne!(
            cacheable_prefix_fingerprint(&opening, RequestRoute::Chat),
            cacheable_prefix_fingerprint(&rewritten_opening, RequestRoute::Chat),
            "a rewritten opening left the fingerprint where it was"
        );

        // Model and tools are inside the hash too, and each on its own: a request that kept
        // its messages and changed either one is a request the upstream cannot match.
        let mut other_model = opening.clone();
        other_model["model"] = json!("another-model");
        assert_ne!(
            cacheable_prefix_fingerprint(&opening, RequestRoute::Chat),
            cacheable_prefix_fingerprint(&other_model, RequestRoute::Chat)
        );
        let mut other_tools = opening.clone();
        other_tools["tools"] = json!([]);
        assert_ne!(
            cacheable_prefix_fingerprint(&opening, RequestRoute::Chat),
            cacheable_prefix_fingerprint(&other_tools, RequestRoute::Chat)
        );
    }

    #[test]
    fn the_prefix_log_counts_the_turns_each_dialect_carries() {
        // The count is what tells a repeated fingerprint from a grown request apart from a
        // shortened one, so it has to read the field the route itself reads: `input` for a
        // Responses body, with `messages` as the fallback `responses_to_anthropic` also takes.
        let chat = chat_turn(&["one", "two", "three"], None);
        assert_eq!(message_count(&chat, RequestRoute::Chat), 3);
        assert_eq!(message_count(&chat, RequestRoute::Messages), 3);

        let responses = json!({
            "model": "gpt-5.5",
            "instructions": "SYS",
            "input": [{"role": "user", "content": "one"}, {"role": "user", "content": "two"}],
        });
        assert_eq!(message_count(&responses, RequestRoute::Responses), 2);

        let responses_as_messages = json!({
            "model": "gpt-5.5",
            "messages": [{"role": "user", "content": "one"}],
        });
        assert_eq!(
            message_count(&responses_as_messages, RequestRoute::Responses),
            1
        );
    }

    #[test]
    fn the_window_budget_is_exactly_4_kib_per_message() {
        // Pins the number, not just the behaviour, and separately from the collision test
        // below: raising this budget changes every fallback affinity key, so it must fail
        // loudly with a reason rather than silently invalidating the residual documented
        // in docs/adr/0017.
        assert_eq!(
            super::AFFINITY_OPENING_MESSAGES,
            2,
            "the window size decides which conversations share an affinity key;              docs/adr/0017 argues the current value and must be rewritten with it"
        );
        assert_eq!(
            super::AFFINITY_MESSAGE_BYTES,
            4 * 1024,
            "the per-message budget decides which conversations share an affinity key;              docs/adr/0017 argues the current value and must be rewritten with it"
        );
    }

    #[test]
    fn the_window_truncates_so_agreement_past_the_cut_does_not_separate() {
        // A deliberate residual, pinned so it is a decision rather than a surprise. The
        // window keeps only the first 4 KiB of each message, so it is byte-identity of
        // those retained prefixes that groups two conversations, not byte-identity of the
        // messages themselves. The shared prefix below is a fixed 8 KiB — deliberately
        // NOT derived from AFFINITY_MESSAGE_BYTES, which would make this test unable to
        // fail — so raising the budget past 8 KiB makes the two tails separate and this
        // assertion fires.
        let shared = "s".repeat(8 * 1024);
        let body = |tail: &str| {
            chat_body(
                &[
                    ("developer", &format!("{shared}{tail}")),
                    ("user", &format!("{shared}{tail}")),
                ],
                "turn",
            )
        };
        assert_eq!(
            key_for(&HeaderMap::new(), &body("alpha distinct tail")),
            key_for(&HeaderMap::new(), &body("bravo distinct tail")),
            "the window is reading past its 4 KiB budget; the residual documented in \
             docs/adr/0017 no longer holds and that paragraph needs rewriting"
        );
    }

    #[test]
    fn conversations_sharing_a_large_system_prompt_do_not_share_a_key() {
        // The same collapse from the other side, and the one an aggregate byte bound
        // creates: pi sends a developer message far larger than any sane bound, so a
        // window that fills up inside it never reaches the first user turn -- the one
        // thing that separates two conversations in a project. Every conversation on
        // that model then hashes to the same key.
        let shared = "s".repeat(15 * 1024);
        let left = chat_body(
            &[("developer", &shared), ("user", "left opening")],
            "left turn",
        );
        let right = chat_body(
            &[("developer", &shared), ("user", "right opening")],
            "right turn",
        );
        assert_ne!(
            key_for(&HeaderMap::new(), &left),
            key_for(&HeaderMap::new(), &right),
            "two conversations sharing a large developer message collapsed onto one key"
        );
    }

    #[test]
    fn conversations_sharing_a_model_and_tools_do_not_share_a_key() {
        // The old fallback hashed only {system, tools, model}, which is exactly what
        // two conversations on one model have in common. This asserts only the derived
        // key: `prompt_cache_key` is a separate signal with its own test, so a break in
        // either one names the one that broke.
        let left = chat_turn(&["left opening"], None);
        let right = chat_turn(&["right opening"], None);
        assert_ne!(
            key_for(&HeaderMap::new(), &left),
            key_for(&HeaderMap::new(), &right)
        );
    }

    #[test]
    fn the_responses_dialect_reads_its_instructions_and_input() {
        // Responses keeps its system prompt in `instructions` and its turns in
        // `input`; both belong in the opening, or two conversations that share
        // one and differ in the other collide on the same account.
        let left = json!({
            "model": "gpt-5.6",
            "instructions": "stable",
            "input": [{"role": "user", "content": "left opening"}],
        });
        let right = json!({
            "model": "gpt-5.6",
            "instructions": "stable",
            "input": [{"role": "user", "content": "right opening"}],
        });
        assert_ne!(
            conversation_key(&HeaderMap::new(), &left, RequestRoute::Responses),
            conversation_key(&HeaderMap::new(), &right, RequestRoute::Responses)
        );
        let reworded = json!({
            "model": "gpt-5.6",
            "instructions": "different",
            "input": [{"role": "user", "content": "left opening"}],
        });
        assert_ne!(
            conversation_key(&HeaderMap::new(), &left, RequestRoute::Responses),
            conversation_key(&HeaderMap::new(), &reworded, RequestRoute::Responses)
        );
    }

    #[test]
    fn the_messages_fallback_key_is_pinned_to_its_derivation() {
        // This literal is sha256 over the concatenation of
        //   {"model":…,"system":…,"tools":…}   (serde_json's default
        //   BTreeMap key order, which is what the fallback has always hashed)
        // and the canonicalized opening: the first two `messages`, each cut to 4 KiB,
        // newline-separated. A literal rather than a recomputation, so re-deriving the
        // same wrong expression in the test cannot pass -- that is the trap this test
        // exists to avoid, and a canonicalization change here costs every live Claude
        // session one cold read.
        let body = json!({
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "stable opening"}],
            "tools": [],
            "messages": [
                {"role": "user", "content": "the first turn"},
                {"role": "assistant", "content": "an answer"},
                {"role": "user", "content": "the second turn"},
            ],
        });
        assert_eq!(
            conversation_key(&HeaderMap::new(), &body, RequestRoute::Messages),
            "prefix:b119ec2db3cacdf6b621b3a3f4367814d1a9b710379f248d2bce62d889203ce6"
        );
    }

    #[test]
    fn the_messages_dialect_separates_conversations_sharing_a_system_prompt() {
        // pi's Messages wire names no session: no `prompt_cache_key` in the body
        // and no header this relay reads (`test/affinity-wire.test.ts` measures
        // it). So the fallback is the only thing that can tell two Claude
        // conversations in one project apart, and hashing `system`+`tools`
        // alone makes them one entry -- the Chat Completions collapse, one
        // dialect over.
        let body = json!({
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "stable opening"}],
            "tools": [],
            "messages": [{"role": "user", "content": "left opening"}],
        });
        let other = json!({
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "stable opening"}],
            "tools": [],
            "messages": [{"role": "user", "content": "right opening"}],
        });
        assert_ne!(
            conversation_key(&HeaderMap::new(), &body, RequestRoute::Messages),
            conversation_key(&HeaderMap::new(), &other, RequestRoute::Messages)
        );

        // And appends keep the key, the same way the other dialects do. The opening
        // is two messages, the shape pi sends: a conversation that starts with a
        // single message settles on its second turn instead, because with one message
        // in hand "this grows" and "this is a different conversation" are the same
        // observation.
        let long = json!({
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "stable opening"}],
            "tools": [],
            "messages": [
                {"role": "user", "content": "the first turn"},
                {"role": "assistant", "content": "an answer"},
                {"role": "user", "content": "the second turn"},
            ],
        });
        let mut grown = long.clone();
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "assistant", "content": "another answer"}));
        grown["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({"role": "user", "content": "a third turn"}));
        assert_eq!(
            conversation_key(&HeaderMap::new(), &long, RequestRoute::Messages),
            conversation_key(&HeaderMap::new(), &grown, RequestRoute::Messages)
        );
    }

    // ---- antigravity: the client boundary ------------------------------------

    fn antigravity_account(project: Option<&str>) -> AvailableAccount {
        AvailableAccount {
            token: TokenData {
                access_token: "google-access".to_string(),
                refresh_token: "google-refresh".to_string(),
                email: "operator@example.com".to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: String::new(),
                provider: ProviderId::antigravity(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: project.map(ToString::to_string),
            },
            device_id: "device".to_string(),
            account_uuid: String::new(),
            provider: ProviderId::antigravity(),
            chatgpt_account_id: None,
        }
    }

    /// One request the local Cloud Code saw.
    #[derive(Debug, Clone)]
    struct SeenRequest {
        agent: String,
        body: Vec<u8>,
    }

    /// A local Cloud Code: each request gets the next scripted
    /// `(status, body)`; the last one repeats. Returns the address and every
    /// request it saw, `User-Agent` and body.
    async fn serve_cloud_code(
        script: Vec<(u16, &'static str)>,
    ) -> (std::net::SocketAddr, Arc<Mutex<Vec<SeenRequest>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let script = Arc::new(script);
        tokio::spawn(async move {
            let app =
                axum::Router::new().fallback(move |headers: HeaderMap, body: axum::body::Bytes| {
                    let log = Arc::clone(&log);
                    let script = Arc::clone(&script);
                    async move {
                        let agent = headers
                            .get("user-agent")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let index = {
                            let mut log = log.lock().expect("log");
                            log.push(SeenRequest {
                                agent,
                                body: body.to_vec(),
                            });
                            log.len() - 1
                        };
                        let (status, body) = script[index.min(script.len() - 1)];
                        (
                            StatusCode::from_u16(status).expect("status"),
                            [("content-type", "application/json")],
                            body,
                        )
                    }
                });
            let _ = axum::serve(listener, app).await;
        });
        (addr, seen)
    }

    const GEMINI_OK: &str = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"pong"}]},"finishReason":"STOP"}]}}"#;
    const UPGRADE_426: &str =
        r#"{"error":{"code":426,"message":"Please update to version 99.0.0 or later."}}"#;
    const EXHAUSTED_429: &str = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"42s"}]}}"#;

    /// AC-6 / F13: a 426 naming a newer Hub version is retried once, with it.
    #[tokio::test]
    async fn an_antigravity_426_is_retried_once_with_the_named_version() {
        let (addr, seen) = serve_cloud_code(vec![(426, UPGRADE_426), (200, GEMINI_OK)]).await;
        let floor = crate::upstream::VersionFloor::new("2.35.2");
        let response = super::send_antigravity_json(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            &floor,
            &antigravity_account(Some("p")),
            json!({"model": "gemini-4-neon-low"}),
            5_000,
        )
        .await
        .expect("the local upstream answers");
        assert_eq!(response.status, StatusCode::OK);
        let seen = seen.lock().expect("seen");
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[1].agent.starts_with("antigravity/hub/99.0.0"),
            "{seen:?}"
        );
        // N14: the retry sends the very envelope the first try did.
        assert!(!seen[0].body.is_empty());
        assert_eq!(seen[1].body, seen[0].body);
    }

    /// L4 / F13: a stream whose 426 retry is refused still hands back the
    /// `retryDelay` its body names.
    #[tokio::test]
    async fn a_refused_antigravity_stream_retry_keeps_its_retry_delay() {
        let (addr, seen) = serve_cloud_code(vec![(426, UPGRADE_426), (429, EXHAUSTED_429)]).await;
        let floor = crate::upstream::VersionFloor::new("2.35.2");
        let response = super::send_antigravity_stream(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            &floor,
            &antigravity_account(Some("p")),
            json!({"model": "gemini-4-neon-low"}),
            5_000,
        )
        .await
        .expect("the local upstream answers");
        assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.retry_hint,
            Some(std::time::Duration::from_secs(42))
        );
        assert_eq!(seen.lock().expect("seen").len(), 2);
    }

    /// F13: a failed stream with no 426 reads its `retryDelay` too.
    #[tokio::test]
    async fn a_refused_antigravity_stream_reads_its_retry_delay() {
        let (addr, _) = serve_cloud_code(vec![(429, EXHAUSTED_429)]).await;
        let floor = crate::upstream::VersionFloor::new("2.35.2");
        let response = super::send_antigravity_stream(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            &floor,
            &antigravity_account(Some("p")),
            json!({"model": "gemini-4-neon-low"}),
            5_000,
        )
        .await
        .expect("the local upstream answers");
        assert_eq!(
            response.retry_hint,
            Some(std::time::Duration::from_secs(42))
        );
    }

    /// F13: the reply the route reads is unwrapped and translated; a 429's
    /// body names the hint unless a header already did.
    #[test]
    fn antigravity_json_unwraps_and_reads_the_retry_delay() {
        let ok = super::antigravity_json(
            UpstreamJsonResponse {
                status: StatusCode::OK,
                body: serde_json::from_str(GEMINI_OK).expect("json"),
                retry_hint: None,
                quota: None,
            },
            "gemini-4-neon-low",
        );
        assert_eq!(ok.body["object"], "chat.completion");
        assert_eq!(ok.body["choices"][0]["message"]["content"], "pong");

        let exhausted = |retry_hint| UpstreamJsonResponse {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: serde_json::from_str(EXHAUSTED_429).expect("json"),
            retry_hint,
            quota: None,
        };
        assert_eq!(
            super::antigravity_json(exhausted(None), "m").retry_hint,
            Some(std::time::Duration::from_secs(42))
        );
        // A header the vendor sent wins over the body.
        assert_eq!(
            super::antigravity_json(exhausted(Some(std::time::Duration::from_secs(7))), "m")
                .retry_hint,
            Some(std::time::Duration::from_secs(7))
        );
    }

    /// F7: a failed catalog fetch is an error, so the last list stays; only an
    /// account without a project falls back to the floor.
    #[tokio::test]
    async fn a_failed_antigravity_catalog_fetch_is_an_error() {
        let (addr, _) = serve_cloud_code(vec![(503, r#"{"error":{"code":503}}"#)]).await;
        let base = format!("http://{addr}");
        let failed = super::fetch_antigravity_models(
            reqwest::Client::new(),
            &base,
            &antigravity_account(Some("p")),
            5_000,
        )
        .await;
        assert!(failed.is_err(), "{failed:?}");

        let floor = super::fetch_antigravity_models(
            reqwest::Client::new(),
            &base,
            &antigravity_account(None),
            5_000,
        )
        .await
        .expect("the floor");
        assert!(floor.ids.contains(&"gemini-4-neon-medium".to_string()));

        let (addr, _) =
            serve_cloud_code(vec![(200, r#"{"models":{"gemini-4-neon-medium":{}}}"#)]).await;
        let live = super::fetch_antigravity_models(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            &antigravity_account(Some("p")),
            5_000,
        )
        .await
        .expect("the live list");
        assert_eq!(live.ids, vec!["gemini-4-neon-medium".to_string()]);
    }

    /// An upstream double that counts Hub version fetches.
    #[derive(Default)]
    struct VersionCountingUpstream {
        version_fetches: std::sync::atomic::AtomicUsize,
    }

    impl UpstreamClient for VersionCountingUpstream {
        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> super::ModelsFuture {
            Box::pin(async { Ok(FetchedModels::new(vec![])) })
        }
        fn fetch_antigravity_version(&self) -> super::VersionFuture {
            self.version_fetches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { bail!("offline") })
        }
    }

    /// F10: the Hub manifest is asked for only while the antigravity pool has
    /// an account, and on every refresh, not once per process.
    #[tokio::test]
    async fn the_hub_version_is_fetched_only_for_an_antigravity_pool() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let upstream = Arc::new(VersionCountingUpstream::default());
        let state = test_state(tmp.path(), upstream.clone());
        super::refresh_model_catalog(&state).await;
        assert_eq!(
            upstream
                .version_fetches
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an install with no antigravity account made a call"
        );

        save_token(tmp.path(), &antigravity_account(Some("p")).token).expect("save");
        let state = test_state(tmp.path(), upstream.clone());
        super::refresh_model_catalog(&state).await;
        super::refresh_model_catalog(&state).await;
        assert_eq!(
            upstream
                .version_fetches
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
    }

    /// A double whose antigravity catalog fetch answers from a script: `true`
    /// lists one live id, `false` fails.
    struct ScriptedCatalogUpstream {
        answers: Mutex<std::collections::VecDeque<bool>>,
    }

    impl UpstreamClient for ScriptedCatalogUpstream {
        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> super::ModelsFuture {
            let live = self
                .answers
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or(false);
            Box::pin(async move {
                if live {
                    Ok(FetchedModels::new(vec![
                        "gemini-4-argon-medium".to_string(),
                    ]))
                } else {
                    bail!("fetchAvailableModels returned 503")
                }
            })
        }
    }

    fn advertised_antigravity(state: &AppState) -> Vec<String> {
        state
            .catalog
            .read()
            .expect("catalog")
            .advertised()
            .into_iter()
            .filter(|model| model.provider.kind == ProviderKind::Antigravity)
            .map(|model| model.id)
            .collect()
    }

    /// N6 / AC-2: a real account (it always has a project) whose first fetch
    /// fails advertises the floor; a live list, once it lands, is never
    /// replaced by it (F7).
    #[tokio::test]
    async fn a_failed_first_antigravity_fetch_advertises_the_floor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &antigravity_account(Some("p")).token).expect("save");
        let upstream = Arc::new(ScriptedCatalogUpstream {
            answers: Mutex::new([false, true, false].into_iter().collect()),
        });
        let state = test_state(tmp.path(), upstream);

        super::refresh_model_catalog(&state).await;
        assert!(
            advertised_antigravity(&state)
                .contains(&"antigravity/gemini-4-neon-medium".to_string()),
            "{:?}",
            advertised_antigravity(&state)
        );
        super::refresh_model_catalog(&state).await;
        assert_eq!(
            advertised_antigravity(&state),
            vec!["antigravity/gemini-4-argon-medium".to_string()]
        );
        super::refresh_model_catalog(&state).await;
        assert_eq!(
            advertised_antigravity(&state),
            vec!["antigravity/gemini-4-argon-medium".to_string()],
            "a failed fetch replaced the live list"
        );
    }

    /// A double whose Hub manifest never answers, and whose catalog does.
    struct SlowManifestUpstream;

    impl UpstreamClient for SlowManifestUpstream {
        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> super::ModelsFuture {
            Box::pin(async {
                Ok(FetchedModels::new(vec![
                    "gemini-4-argon-medium".to_string(),
                ]))
            })
        }
        fn fetch_antigravity_version(&self) -> super::VersionFuture {
            Box::pin(std::future::pending())
        }
    }

    /// N15: a Hub manifest that never answers does not hold up the catalog: the
    /// refresh returns and the live list is in place while the fetch is still
    /// out.
    #[tokio::test]
    async fn a_slow_hub_manifest_does_not_delay_the_catalog() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &antigravity_account(Some("p")).token).expect("save");
        let state = test_state(tmp.path(), Arc::new(SlowManifestUpstream));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::refresh_model_catalog(&state),
        )
        .await
        .expect("the catalog refresh waited on the manifest");
        assert_eq!(
            advertised_antigravity(&state),
            vec!["antigravity/gemini-4-argon-medium".to_string()]
        );
    }

    /// S1: anthropic's list is asked for in one page of up to 1000 models, not
    /// the API's default 20.
    #[test]
    fn anthropic_s_model_list_is_asked_for_in_one_large_page() {
        let url = url::Url::parse(&super::anthropic_models_url()).expect("url");
        assert_eq!(url.path(), "/v1/models");
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "limit")
                .map(|(_, v)| v.into_owned()),
            Some("1000".to_string())
        );
    }

    /// A double that answers a catalog fetch as the real client does for an
    /// account with no project: with the floor.
    struct NoProjectUpstream;

    impl UpstreamClient for NoProjectUpstream {
        fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
            unreachable!()
        }
        fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
            unreachable!()
        }
        fn fetch_models(
            &self,
            _kind: ProviderKind,
            _account: AvailableAccount,
            _config: Arc<Config>,
        ) -> super::ModelsFuture {
            Box::pin(async { Ok(super::antigravity_static_models()) })
        }
    }

    /// N2: an account with no project gets the floor, and the floor is not a
    /// list the upstream gave, so it cannot say antigravity lacks an id that a
    /// configured endpoint lists.
    #[tokio::test]
    async fn a_no_project_account_s_floor_is_not_a_live_list() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &antigravity_account(None).token).expect("save");
        let state = test_state(tmp.path(), Arc::new(NoProjectUpstream));
        super::refresh_model_catalog(&state).await;
        let mut catalog = state.catalog.write().expect("catalog");
        assert!(catalog.lists(ProviderKind::Antigravity));
        catalog.set_generic(
            "opencode",
            FetchedModels::new(vec!["gemini-3-flash".to_string()]),
        );
        assert_eq!(
            catalog.resolve(
                "gemini-3-flash",
                &std::collections::BTreeMap::new(),
                super::MakerPool::Serving
            ),
            Ok(Some(ProviderId::antigravity()))
        );
    }
}
