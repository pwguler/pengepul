use super::{admin_state, test_config, token};
use crate::{tokens::save_token, types::ProviderId};
use axum::{Router, http::StatusCode};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest, handshake::server::Request},
};

#[tokio::test]
async fn codex_socket_reuses_one_authenticated_connection_across_turns() {
    check_socket(false).await;
}

#[tokio::test]
async fn codex_profile_pins_the_socket_without_session_affinity() {
    check_socket(true).await;
}

fn socket_state(tmp: &tempfile::TempDir, profile: bool) -> super::super::AppState {
    let mut credential = token("test@example.org", "upstream-key", "2099-01-01T00:00:00Z");
    credential.provider = ProviderId::codex();
    save_token(tmp.path(), &credential).unwrap();
    let mut cfg = test_config(tmp.path().into());
    if profile {
        credential.email = "z@example.org".into();
        credential.access_token = "other".into();
        save_token(tmp.path(), &credential).unwrap();
        cfg.codex_routing = Some(crate::accounts::routing::CodexRouting::default());
    }
    let managers = super::super::build_account_managers(&cfg);
    let mut state = admin_state(tmp.path(), cfg);
    state.account_managers = std::sync::Arc::new(managers);
    state
}

async fn check_socket(profile: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let state = socket_state(&tmp, profile);
    let vendor = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("ws://{}/responses", vendor.local_addr().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/responses", super::super::codex_ws::route(target))
        .with_state(state.clone());
    let relay = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(
        matches!(connect_async(&url).await, Err(Error::Http(r)) if r.status() == StatusCode::UNAUTHORIZED)
    );
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer sk-test".parse().unwrap());
    req.headers_mut()
        .insert("session-id", "session-a".parse().unwrap());
    req.headers_mut()
        .insert("thread-id", "thread-a".parse().unwrap());
    reject_other_provider(req.clone()).await;
    let (mut client, _) = connect_async(req).await.unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = vendor.accept().await.unwrap();
        #[expect(
            clippy::result_large_err,
            reason = "tungstenite fixes the handshake callback error type"
        )]
        let mut upstream = accept_hdr_async(tcp, |req: &Request, res| {
            assert_eq!(req.headers()["authorization"], "Bearer upstream-key");
            assert_eq!(req.headers()["session-id"], "session-a");
            assert_eq!(req.headers()["thread-id"], "thread-a");
            Ok(res)
        })
        .await
        .unwrap();
        for n in 0..3 {
            let frame = upstream.next().await.unwrap().unwrap();
            let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(body["model"], "gpt-6.3-astra");
            assert_eq!(body["prompt_cache_key"], "session-a");
            if n == 0 {
                assert_eq!(body["generate"], false);
            }
            if n == 2 {
                assert_eq!(body["previous_response_id"], "resp_1");
            }
            if n == 1 {
                upstream.send(Message::text(json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":28,"window_minutes":10080,"resets_at":2_100_000_000}}}).to_string())).await.unwrap();
            }
            let done = json!({"type":"response.completed","response":{"id":format!("resp_{n}"),"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":80},"output_tokens":2}}});
            upstream
                .send(Message::text(done.to_string()))
                .await
                .unwrap();
        }
    });
    for n in 0..3 {
        let mut body = json!({"type":"response.create","model":"codex/gpt-6.3-astra","input":[]});
        if n == 0 {
            body["generate"] = json!(false);
        }
        if n == 2 {
            body["previous_response_id"] = json!("resp_1");
        }
        client.send(Message::text(body.to_string())).await.unwrap();
        if n == 1 {
            let event = client.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(event.to_text().unwrap()).unwrap();
            assert_eq!(event["type"], "codex.rate_limits");
        }
        let msg = tokio::time::timeout(std::time::Duration::from_secs(4), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(
            response["response"]["id"],
            format!("resp_{n}"),
            "{response}"
        );
    }
    server.await.unwrap();
    let close = tokio::time::timeout(std::time::Duration::from_secs(3), client.next())
        .await
        .unwrap();
    assert!(matches!(close, Some(Ok(Message::Close(_))) | None));
    let snapshots = state.account_managers.codex.lock().await.snapshots();
    assert_eq!(snapshots[0]["quota"]["windows"]["week"]["usedPct"], 28.0);
    assert_eq!(snapshots[0]["totalCacheReadInputTokens"], 240);
    assert_eq!(snapshots[0]["totalInputTokens"], 60);
    relay.abort();
}

#[test]
fn codex_native_responses_preserve_tools_and_reasoning() {
    use super::super::{ProviderKind, RequestRoute, upstream_request_body};
    let request = json!({
        "model": "codex/gpt-6.3-astra",
        "input": [{"type":"reasoning", "encrypted_content":"opaque"}],
        "include": ["reasoning.encrypted_content"],
        "parallel_tool_calls": true,
        "max_output_tokens": 128_000,
        "prompt_cache_retention": "24h",
        "prompt_cache_key": "key-a"
    });
    let body = upstream_request_body(
        ProviderKind::Codex,
        RequestRoute::Responses,
        &request,
        "gpt-6.3-astra",
    );
    for key in [
        "parallel_tool_calls",
        "max_output_tokens",
        "input",
        "include",
        "prompt_cache_key",
    ] {
        assert_eq!(body[key], request[key]);
    }
    assert!(body.get("prompt_cache_retention").is_none());
    let mut headers = std::collections::BTreeMap::new();
    super::super::codex_ws::session_headers(
        &mut headers,
        &std::collections::BTreeMap::new(),
        &body,
    );
    assert_eq!(headers["session-id"], "key-a");
    assert_eq!(headers["x-client-request-id"], "key-a");
}

#[test]
fn native_codex_session_and_request_ids_can_differ() {
    let mut out = std::collections::BTreeMap::new();
    super::super::codex_ws::session_headers(
        &mut out,
        &[
            ("session_id".into(), "physical".into()),
            ("x-client-request-id".into(), "logical".into()),
        ]
        .into(),
        &json!({"prompt_cache_key":"logical"}),
    );
    assert_eq!(out["session_id"], "physical");
    assert_eq!(out["x-client-request-id"], "logical");
    assert!(!out.contains_key("session-id"));
}

#[test]
fn native_codex_keeps_the_developer_prefix_once() {
    use super::super::{ProviderKind, RequestRoute, upstream_request_body};
    let req =
        json!({"messages":[{"role":"system","content":"rules"},{"role":"user","content":"test"}]});
    for model in ["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6.10", "gpt-7"] {
        let translated =
            upstream_request_body(ProviderKind::Codex, RequestRoute::Chat, &req, model);
        assert_eq!(translated["input"][0]["role"], "developer");
        assert_eq!(translated["input"][0]["content"][0]["text"], "rules");
        assert_eq!(translated["input"][1]["role"], "user");
        assert!(translated.get("instructions").is_none());
        let native = upstream_request_body(
            ProviderKind::Codex,
            RequestRoute::Responses,
            &translated,
            model,
        );
        assert_eq!(native, translated);
    }
    for model in ["gpt-5.4", "gpt-6-astra", "gpt-6.1-sol"] {
        let translated =
            upstream_request_body(ProviderKind::Codex, RequestRoute::Chat, &req, model);
        assert_eq!(translated["instructions"], "rules");
        assert_eq!(translated["input"][0]["role"], "user");
    }
}

#[test]
fn compressed_responses_are_limited_after_decoding() {
    use super::super::{BodyLimit, decode_responses_zstd};
    let raw = json!({"input":"a".repeat(4096)}).to_string();
    let data = zstd::encode_all(raw.as_bytes(), 1).unwrap();
    let limit = raw.len() as u64;
    assert!(decode_responses_zstd(&data, BodyLimit::Limited(limit)).is_ok());
    assert_eq!(
        decode_responses_zstd(&data, BodyLimit::Limited(limit - 1))
            .unwrap_err()
            .status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        decode_responses_zstd(b"bad", BodyLimit::Unlimited)
            .unwrap_err()
            .status,
        StatusCode::BAD_REQUEST
    );
}

async fn reject_other_provider(req: Request) {
    let (mut invalid, _) = connect_async(req).await.unwrap();
    let other =
        json!({"type":"response.create", "model":"anthropic/claude-sonnet-4-6", "input":[]});
    invalid
        .send(Message::text(other.to_string()))
        .await
        .unwrap();
    let rejected = invalid.next().await.unwrap().unwrap();
    let error: Value = serde_json::from_str(rejected.to_text().unwrap()).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["status"], 400);
}
