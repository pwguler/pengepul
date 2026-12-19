//! A client socket owns one upstream socket. A continuation is valid only on
//! that connection, so never replay a submitted turn on another account.
use super::{
    AppError, AppState, BodyLimit, ProviderId, ProviderKind, RequestRoute, ResolvedRequest,
    cloaked_config, codex_headers, header_str, headers_to_map, next_provider_account,
    record_provider_failure, record_provider_success, require_api_key, resolve_route_request,
    usage_from_response,
};
use crate::types::AvailableAccount;
use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{MethodRouter, get},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

const SESSION_NAMES: [&str; 3] = ["x-session-id", "session-id", "session_id"];

pub(super) fn session(headers: &HeaderMap) -> Option<&str> {
    SESSION_NAMES
        .iter()
        .find_map(|name| header_str(headers, name))
}

pub(super) fn cache_key(body: &mut Value, headers: &HeaderMap) {
    if body.get("prompt_cache_key").is_none()
        && let Some(id) = session(headers)
    {
        body["prompt_cache_key"] = json!(id);
    }
}

pub(super) fn session_headers(
    out: &mut BTreeMap<String, String>,
    incoming: &BTreeMap<String, String>,
    body: &Value,
) {
    let id = SESSION_NAMES
        .iter()
        .find_map(|name| {
            incoming
                .get(*name)
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            body.get("prompt_cache_key")?.as_str().filter(|v| {
                !v.trim().is_empty() && v.len() <= 64 && HeaderValue::from_str(v).is_ok()
            })
        });
    if let Some(id) = id {
        // Hermes and OpenClaw use the underscore spelling for native SSE.
        let name = if incoming.get("session_id").is_some_and(|value| value == id) {
            "session_id"
        } else {
            "session-id"
        };
        out.insert(name.into(), id.into());
        out.insert("x-client-request-id".into(), id.into());
    }
    for name in [
        "thread-id",
        "x-client-request-id",
        "x-codex-turn-state",
        "x-codex-turn-metadata",
        "x-codex-window-id",
        "x-codex-beta-features",
        "x-codex-exclude",
        "x-codex-exclude-stream-fields",
    ] {
        if let Some(value) = incoming.get(name) {
            out.insert(name.into(), value.clone());
        }
    }
}

pub(super) fn route(target: String) -> MethodRouter<AppState> {
    get(
        move |State(state): State<AppState>, headers: HeaderMap, ws: WebSocketUpgrade| async move {
            if let Err(err) = require_api_key(&state, &headers, false) {
                return err.into_response();
            }
            let ws = match state.body_limit {
                BodyLimit::Limited(n) => {
                    ws.max_message_size(usize::try_from(n).unwrap_or(usize::MAX))
                }
                BodyLimit::Unlimited => ws.max_message_size(usize::MAX),
            };
            ws.on_upgrade(move |mut socket| async move {
                if let Err(err) = serve(&state, &headers, &mut socket, &target).await {
                    let error = json!({
                        "type": "error", "status": err.status.as_u16(),
                        "error": {"type":"relay_error", "message":err.message}
                    });
                    let _ = socket.send(Message::Text(error.to_string().into())).await;
                }
                let _ = socket.send(Message::Close(None)).await;
            })
        },
    )
}

fn invalid(detail: &str) -> AppError {
    AppError::simple(StatusCode::BAD_REQUEST, detail)
}
fn disconnected() -> AppError {
    AppError::simple(StatusCode::BAD_GATEWAY, "Codex WebSocket disconnected")
}

async fn turn(
    state: &AppState,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<(ResolvedRequest, Value), AppError> {
    require_api_key(state, headers, true)?;
    let mut body: Value = serde_json::from_slice(raw).map_err(|_| invalid("invalid JSON"))?;
    if body["type"] != "response.create" {
        return Err(invalid("expected response.create"));
    }
    let request = resolve_route_request(state, headers, &body, RequestRoute::Responses).await?;
    if request.provider.kind != ProviderKind::Codex {
        return Err(invalid("WebSocket requires a Codex model"));
    }
    body["model"] = json!(request.model);
    body["store"] = json!(false);
    cache_key(&mut body, headers);
    Ok((request, body))
}

fn handshake(
    target: &str,
    state: &AppState,
    headers: &HeaderMap,
    body: &Value,
    account: &AvailableAccount,
) -> Result<axum::http::Request<()>, AppError> {
    let mut req = target.into_client_request().map_err(|_| disconnected())?;
    let mut out = codex_headers(account, true, &cloaked_config(state));
    session_headers(&mut out, &headers_to_map(headers), body);
    out.remove("Accept");
    out.remove("Content-Type");
    let beta = header_str(headers, "openai-beta")
        .filter(|v| v.contains("responses_websockets="))
        .unwrap_or("responses_websockets=2026-02-06");
    out.insert("OpenAI-Beta".into(), beta.into());
    for (k, v) in out {
        let name = axum::http::HeaderName::from_bytes(k.as_bytes()).map_err(|_| disconnected())?;
        req.headers_mut()
            .insert(name, HeaderValue::from_str(&v).map_err(|_| disconnected())?);
    }
    Ok(req)
}

type Upstream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Connection {
    upstream: Upstream,
    account: AvailableAccount,
    conversation: String,
    pending: Option<String>,
}

impl Connection {
    async fn open(
        state: &AppState,
        headers: &HeaderMap,
        target: &str,
        request: &ResolvedRequest,
        body: &Value,
        silence: Duration,
    ) -> Result<Self, AppError> {
        let provider = ProviderId::codex();
        let attempts = super::provider_account_count(state, provider.clone())
            .await
            .max(1);
        let mut plan = crate::accounts::routing::Plan::default();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let account = if let Some(q) = &request.routing {
                match super::profiled_account(state, &request.conversation, q, &mut plan).await {
                    Ok(account) => account,
                    Err(e) if e.error_type == Some("token_refresh_failed") => {
                        plan.retry(401);
                        continue;
                    }
                    Err(_) if plan.status != 0 => {
                        return Err(AppError::simple(
                            StatusCode::from_u16(plan.status).unwrap_or(StatusCode::BAD_GATEWAY),
                            "Codex WebSocket handshake failed",
                        ));
                    }
                    Err(e) => return Err(e),
                }
            } else {
                next_provider_account(state, provider.clone(), &request.conversation).await?
            };
            let req = handshake(target, state, headers, body, &account)?;
            let status = match timeout(silence, connect_async(req)).await {
                Ok(Ok((upstream, response))) => {
                    let quota = crate::quota::codex_headers(response.headers(), &super::now_iso());
                    super::record_provider_quota(state, &provider, &account, quota).await;
                    return Ok(Self {
                        upstream,
                        account,
                        conversation: request.conversation.clone(),
                        pending: None,
                    });
                }
                Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
                    let quota = crate::quota::codex_headers(response.headers(), &super::now_iso());
                    super::record_provider_quota(state, &provider, &account, quota).await;
                    response.status()
                }
                _ => StatusCode::BAD_GATEWAY,
            };
            super::record_model_failure(
                state,
                provider.clone(),
                &account,
                status,
                None,
                None,
                &request.model,
            )
            .await;
            let retry = if request.routing.is_some() {
                plan.retry(status.as_u16())
            } else {
                attempt < attempts && super::should_retry_upstream_status(status)
            };
            if !retry {
                return Err(AppError::simple(status, "Codex WebSocket handshake failed"));
            }
        }
    }

    async fn send(
        &mut self,
        body: Value,
        model: String,
        silence: Duration,
    ) -> Result<(), AppError> {
        self.pending = Some(model);
        timeout(silence, self.upstream.send(Frame::text(body.to_string())))
            .await
            .map_err(|_| disconnected())?
            .map_err(|_| disconnected())
    }

    async fn observe(&mut self, state: &AppState, text: &str) -> Result<(), AppError> {
        let event: Value = serde_json::from_str(text).map_err(|_| disconnected())?;
        if event["type"] == "codex.rate_limits" {
            let quota = crate::quota::codex_event("", &event, &super::now_iso());
            super::record_provider_quota(state, &ProviderId::codex(), &self.account, quota).await;
            return Ok(());
        }
        let Some(model) = self.pending.as_ref() else {
            return Ok(());
        };
        match event["type"].as_str() {
            Some("response.completed" | "response.incomplete" | "response.done") => {
                record_provider_success(
                    state,
                    ProviderId::codex(),
                    &self.account,
                    usage_from_response(&event["response"]),
                    model,
                )
                .await;
            }
            Some("error" | "response.failed") => {
                let status = event["status"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .and_then(|v| StatusCode::from_u16(v).ok())
                    .unwrap_or(StatusCode::BAD_REQUEST);
                super::record_model_failure(
                    state,
                    ProviderId::codex(),
                    &self.account,
                    status,
                    None,
                    None,
                    model,
                )
                .await;
            }
            _ => return Ok(()),
        }
        self.pending = None;
        Ok(())
    }

    async fn next_turn(
        &mut self,
        state: &AppState,
        headers: &HeaderMap,
        bytes: &[u8],
        silence: Duration,
    ) -> Result<(), AppError> {
        if self.pending.is_some() {
            return Err(invalid("response already in progress"));
        }
        let (request, body) = turn(state, headers, bytes).await?;
        if self.conversation != request.conversation {
            return Err(invalid(
                "session changed, reconnect to start a new conversation",
            ));
        }
        let account = if let Some(q) = &request.routing {
            let mut plan = crate::accounts::routing::Plan::default();
            plan.pin = Some(self.account.token.email.clone());
            super::profiled_account(state, &request.conversation, q, &mut plan).await?
        } else {
            next_provider_account(state, ProviderId::codex(), &request.conversation).await?
        };
        if self.account.token.email != account.token.email {
            return Err(invalid(
                "account changed, reconnect to start a new conversation",
            ));
        }
        self.send(body, request.model, silence).await
    }

    async fn forward(
        &mut self,
        state: &AppState,
        headers: &HeaderMap,
        client: &mut WebSocket,
        silence: Duration,
    ) -> Result<(), AppError> {
        loop {
            let text = tokio::select! {
                message = read_client(client) => {
                    let Some(bytes) = message? else { return Ok(()) };
                    self.next_turn(state, headers, &bytes, silence).await?;
                    continue;
                }
                frame = self.upstream.next() => match frame {
                    Some(Ok(Frame::Text(t))) => t.to_string(),
                    Some(Ok(Frame::Binary(b))) => String::from_utf8(b.to_vec()).map_err(|_| disconnected())?,
                    Some(Ok(Frame::Ping(_) | Frame::Pong(_))) => continue,
                    _ if self.pending.is_some() => return Err(disconnected()),
                    _ => return Ok(()),
                },
                () = tokio::time::sleep(silence) => {
                    return if self.pending.is_some() { Err(disconnected()) } else { Ok(()) };
                }
            };
            self.observe(state, &text).await?;
            timeout(silence, client.send(Message::Text(text.into())))
                .await
                .map_err(|_| disconnected())?
                .map_err(|_| disconnected())?;
        }
    }
}

async fn read_client(client: &mut WebSocket) -> Result<Option<axum::body::Bytes>, AppError> {
    loop {
        match client.recv().await {
            Some(Ok(Message::Text(s))) => return Ok(Some(s.into())),
            Some(Ok(Message::Binary(b))) => return Ok(Some(b)),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Err(_)) => return Err(invalid("invalid WebSocket frame")),
            _ => return Ok(None),
        }
    }
}

async fn serve(
    state: &AppState,
    headers: &HeaderMap,
    client: &mut WebSocket,
    target: &str,
) -> Result<(), AppError> {
    let silence = Duration::from_millis(state.config.timeouts.stream_messages_ms);
    let Some(bytes) = timeout(silence, read_client(client))
        .await
        .map_err(|_| disconnected())??
    else {
        return Ok(());
    };
    let (request, body) = turn(state, headers, &bytes).await?;
    let mut connection = Connection::open(state, headers, target, &request, &body, silence).await?;
    let result = async {
        connection.send(body, request.model, silence).await?;
        connection.forward(state, headers, client, silence).await
    }
    .await;
    if connection.pending.is_some() {
        if result
            .as_ref()
            .is_err_and(|err| err.status.is_server_error())
        {
            record_provider_failure(
                state,
                ProviderId::codex(),
                &connection.account,
                StatusCode::BAD_GATEWAY,
                None,
                None,
            )
            .await;
        } else {
            super::record_provider_refusal(state, &ProviderId::codex(), &connection.account).await;
        }
    }
    result
}
