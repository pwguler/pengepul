use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::body::{Body, Bytes};
use http_body_util::BodyExt;
use pengepul::app::{
    CliVersionsFuture, ModelsFuture, UpstreamClient, UpstreamFuture, UpstreamJsonResponse,
    UpstreamRequest, UpstreamSseFuture, UpstreamSseResponse, create_app, create_app_with_upstream,
};
use pengepul::cloaking_versions::CliVersions;
use pengepul::config::{
    BodyLimit, CloakingConfig, Config, DEFAULT_BODY_LIMIT_BYTES, DebugMode, QuotaConfig,
    TimeoutConfig, load_config,
};
use pengepul::models::{FetchedModels, ModelMetadata, ModelPricing};
use pengepul::quota::{QuotaSnapshot, QuotaWindow};
use pengepul::tokens::save_token;
use pengepul::types::{AvailableAccount, ProviderId, ProviderKind, TokenData};
use pengepul::upstream::Threading;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Default)]
struct FakeUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
    /// What each Provider's model fetch returns; a Provider left out lists nothing.
    listed: Vec<(ProviderKind, Vec<&'static str>)>,
    /// The metadata every model fetch carries beside its ids.
    metadata: BTreeMap<String, ModelMetadata>,
}

impl FakeUpstream {
    fn calls(&self) -> Vec<UpstreamRequest> {
        self.calls.lock().expect("calls lock").clone()
    }
}

#[derive(Default)]
struct RetryUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl RetryUpstream {
    fn calls(&self) -> Vec<UpstreamRequest> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl UpstreamClient for RetryUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("generic chat not used in retry test")
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("generic stream not used in retry test")
    }

    fn anthropic_messages(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let status = if request.account.token.access_token.contains("alice") {
            axum::http::StatusCode::TOO_MANY_REQUESTS
        } else {
            axum::http::StatusCode::OK
        };
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status,
                body: if status.is_success() {
                    json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{"type": "text", "text": "pong"}],
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    })
                } else {
                    json!({"error": {"message": "rate limited"}})
                },
            })
        })
    }

    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("stream not used in retry test")
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in retry test")
    }

    fn codex_responses(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                body: json!({"error": {"message": "overloaded"}}),
            })
        })
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in retry test")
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

impl UpstreamClient for FakeUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("generic chat not used in fake tests")
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("generic stream not used in fake tests")
    }

    fn anthropic_messages(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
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

    fn anthropic_messages_stream(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(
                        b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"pong\"}}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    )),
                    Ok(Bytes::from_static(b"event: message_stop\ndata: {}\n\n")),
                ])),
            })
        })
    }

    fn anthropic_count_tokens(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({"input_tokens": 2}),
            })
        })
    }

    fn codex_responses(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "resp_1",
                    "object": "response",
                    "status": "completed",
                    "model": "gpt-5.4",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]
                    }],
                    "output_text": "ok",
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                }),
            })
        })
    }

    fn codex_responses_stream(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(b"event: codex.rate_limits\ndata: {\"rate_limits\":{\"primary\":{\"used_percent\":42,\"window_minutes\":300,\"reset_at\":2100000000}}}\n\n")),
                    Ok(Bytes::from_static(
                        b"event: response.created\ndata: {\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\"}}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: response.completed\ndata: {\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                    )),
                    Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                ])),
            })
        })
    }

    fn antigravity_generate(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({"response": {"candidates": [{
                    "content": {"role": "model", "parts": [{"text": "ok"}]},
                    "finishReason": "STOP"}]}}),
            })
        })
    }

    fn fetch_models(
        &self,
        kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        let ids = self
            .listed
            .iter()
            .filter(|(listed, _)| *listed == kind)
            .flat_map(|(_, ids)| ids.iter().map(|id| (*id).to_string()))
            .collect();
        let metadata = self.metadata.clone();
        Box::pin(async move { Ok(FetchedModels::with_metadata(ids, metadata)) })
    }
}

fn config(auth_dir: PathBuf) -> Config {
    Config {
        host: String::new(),
        port: 8317,
        auth_dir,
        api_keys: HashSet::from(["sk-test".to_string()]),
        body_limit: BodyLimit::Limited(DEFAULT_BODY_LIMIT_BYTES),
        cloaking: CloakingConfig {
            cli_version: "2.1.88".to_string(),
            entrypoint: "cli".to_string(),
            codex: BTreeMap::default(),
            message_threads: true,
        },
        timeouts: TimeoutConfig {
            messages_ms: 120_000,
            stream_messages_ms: 600_000,
            count_tokens_ms: 30_000,
        },
        stats_enabled: true,
        debug: DebugMode::Off,
        providers: BTreeMap::default(),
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

async fn json_response(app: axum::Router, request: axum::http::Request<Body>) -> (u16, Value) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, serde_json::from_slice(&body).expect("json body"))
}

async fn raw_response(
    app: axum::Router,
    request: axum::http::Request<Body>,
) -> (u16, axum::http::HeaderMap, String) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8(body.to_vec()).expect("utf8 body"),
    )
}

#[tokio::test]
async fn app_auth_and_no_account_responses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app(config(tmp.path().to_path_buf()));

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"status": "ok"}));

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(body["error"]["message"], "missing API key");

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer wrong")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model": "claude-sonnet-4-6", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(body["error"]["message"], "invalid API key");

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"model": "anthropic/claude-sonnet-4-6", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["type"], "no_account_for_provider");

    // C1: a bare id names its maker's missing login instead, as a 404 a client
    // does not retry.
    let (status, body) = post_model(&app, "/v1/messages", "claude-sonnet-4-6").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["type"], "model_not_served");
    assert_eq!(
        body["error"]["message"],
        "claude-sonnet-4-6 is not served by anthropic: no anthropic account; \
         run `pengepul login --provider anthropic`"
    );

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"model": "codex/gpt-5.4", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 501);
    assert_eq!(body["error"]["provider"], "codex");
}

#[tokio::test]
async fn request_without_model_is_rejected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app(config(tmp.path().to_path_buf()));

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"messages": [{"role": "user", "content": "hi"}]}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400, "missing model must be rejected, not defaulted");
    assert_eq!(body["error"]["message"], "model is required");

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"messages": [{"role": "user", "content": "hi"}]}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["message"], "model is required");
}

#[tokio::test]
async fn removed_provider_model_ids_are_rejected_as_unknown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    // A removed provider's prefixed model id is rejected by the generic unknown-model
    // path and never reaches an upstream.
    for uri in ["/v1/chat/completions", "/v1/messages", "/v1/responses"] {
        let (status, body) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "256")
                .body(Body::from(
                    json!({
                        "model": "opencode/glm-5.1",
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(status, 400, "{uri}: expected 400, got {status}: {body}");
        assert_eq!(body["error"]["message"], "unknown model: opencode/glm-5.1");
        assert!(
            upstream.calls().is_empty(),
            "{uri}: upstream must not be called"
        );
    }
}

#[tokio::test]
async fn app_models_returns_a_well_formed_list() {
    // The catalog is populated off the request path from live upstream fetches; the fake
    // upstream returns nothing, so this asserts the response contract, not its content.
    // Real catalog content is verified against live accounts.
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/v1/models")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["object"], "list");
    assert!(body["data"].is_array(), "data must be a list");
}

#[tokio::test]
async fn app_rejects_an_unknown_model() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    // An id no fetched list and no maker rule claims is rejected, not silently routed.
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"model": "mistral-large-9", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 400);
    assert_eq!(body["error"]["message"], "unknown model: mistral-large-9");
}

/// A client request for `model` on `uri`, carrying what every model route requires.
async fn post_model(app: &axum::Router, uri: &str, model: &str) -> (u16, Value) {
    json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "256")
            .body(Body::from(
                json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap(),
    )
    .await
}

/// `/v1/models` once the catalog refresh, which runs on a spawned task after app creation,
/// advertises `expected`; bounded, then whatever it advertises.
async fn advertised_once(app: &axum::Router, expected: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for _ in 0..100 {
        let (status, body) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .uri("/v1/models")
                .header("authorization", "Bearer sk-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        ids = body["data"]
            .as_array()
            .expect("data")
            .iter()
            .filter_map(|item| item["id"].as_str().map(ToOwned::to_owned))
            .collect();
        if ids.iter().any(|id| id == expected) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    ids.sort();
    ids
}

fn allowing(mut config: Config, provider: &str, models: &[&str]) -> Config {
    config.allow.insert(
        provider.to_string(),
        models.iter().map(|id| (*id).to_string()).collect(),
    );
    config
}

fn listing_anthropic_and_codex() -> Arc<FakeUpstream> {
    Arc::new(FakeUpstream {
        listed: vec![
            (
                ProviderKind::Anthropic,
                vec!["claude-opus-5-5", "claude-sonnet-5-5", "mythos-preview"],
            ),
            (ProviderKind::Codex, vec!["gpt-5.5", "gpt-5.4"]),
        ],
        ..FakeUpstream::default()
    })
}

#[tokio::test]
async fn an_allow_list_narrows_v1_models_for_its_provider_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    save_provider_token(tmp.path(), ProviderId::codex(), "carol@example.com");
    let config = allowing(
        config(tmp.path().to_path_buf()),
        "anthropic",
        &["claude-opus-5-5", "claude-opus-9"],
    );
    let app = create_app_with_upstream(config, listing_anthropic_and_codex());

    let ids = advertised_once(&app, "codex/gpt-5.5").await;

    // claude-opus-9 is allowed but not listed, so it is not advertised; codex has no allow
    // list and advertises everything it lists.
    assert_eq!(
        ids,
        [
            "anthropic/claude-opus-5-5",
            "codex/gpt-5.4",
            "codex/gpt-5.5"
        ]
    );
}

#[tokio::test]
async fn a_model_outside_its_providers_allow_list_is_refused_on_every_route() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let config = allowing(
        allowing(
            config_with_groq(tmp.path().to_path_buf()),
            "anthropic",
            &["claude-opus-5-5"],
        ),
        "groq",
        &["llama-3.3-70b"],
    );
    let upstream = listing_anthropic_and_codex();
    let app = create_app_with_upstream(config, upstream.clone());
    // Once the list is in, `mythos-preview` resolves to anthropic by that list alone.
    advertised_once(&app, "anthropic/claude-opus-5-5").await;

    for (model, native, provider) in [
        (
            "anthropic/claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "anthropic",
        ),
        // bare, listed nowhere, resolved by the prefix heuristic
        ("claude-haiku-9", "claude-haiku-9", "anthropic"),
        // bare, resolved by the fetched list
        ("mythos-preview", "mythos-preview", "anthropic"),
        ("groq/llama-3.1-8b", "llama-3.1-8b", "groq"),
    ] {
        for uri in [
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/messages",
            "/v1/messages/count_tokens",
        ] {
            let (status, body) = post_model(&app, uri, model).await;

            assert_eq!(status, 400, "{uri} {model}: {body}");
            assert_eq!(
                body["error"]["message"],
                format!(
                    "model not allowed: {model} ({native} is not in the {provider} allow list)"
                ),
                "{uri} {model}"
            );
            assert_eq!(body["error"]["type"], "model_not_allowed", "{uri} {model}");
            assert_eq!(body["error"]["provider"], provider, "{uri} {model}");
        }
    }
    assert!(
        upstream.calls().is_empty(),
        "a refused model reached the upstream"
    );
    // Refused before an Account was chosen: nothing is booked against one.
    let (_, accounts) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    for pool in ["anthropic", "groq"] {
        let account = &accounts["providers"][pool]["accounts"][0];
        assert_eq!(account["totalRequests"], 0, "{pool}: {account}");
    }
}

#[tokio::test]
async fn an_allowed_model_and_a_provider_without_an_allow_list_are_served_as_before() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    save_provider_token(tmp.path(), ProviderId::codex(), "carol@example.com");
    let config = allowing(
        config(tmp.path().to_path_buf()),
        "anthropic",
        &["claude-opus-5-5"],
    );
    let upstream = listing_anthropic_and_codex();
    let app = create_app_with_upstream(config, upstream.clone());

    for (uri, model) in [
        ("/v1/messages", "anthropic/claude-opus-5-5"),
        ("/v1/messages", "claude-opus-5-5"),
        ("/v1/messages/count_tokens", "anthropic/claude-opus-5-5"),
        ("/v1/chat/completions", "claude-opus-5-5"),
        ("/v1/responses", "codex/gpt-5.4"),
        // no allow list: an id codex does not list still routes by shape, as before
        ("/v1/responses", "gpt-7"),
    ] {
        let (status, body) = post_model(&app, uri, model).await;
        assert_eq!(status, 200, "{uri} {model}: {body}");
    }
    let asked = upstream
        .calls()
        .iter()
        .map(|call| call.body["model"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        asked,
        [
            "claude-opus-5-5",
            "claude-opus-5-5",
            "claude-opus-5-5",
            "claude-opus-5-5",
            "gpt-5.4",
            "gpt-7"
        ]
    );
}

#[tokio::test]
async fn admin_reload_rereads_the_allow_lists() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    let config_path = tmp.path().join("config.yaml");
    let write = |rest: &str| {
        std::fs::write(
            &config_path,
            format!(
                "auth-dir: {}\napi-keys: [sk-test]\nquota:\n  poll: false\n{rest}",
                tmp.path().display()
            ),
        )
        .expect("write config");
    };
    let groq = "  groq:\n    base-url: https://api.groq.com/openai/v1\n";
    write(&format!(
        "providers:\n  anthropic:\n    allow: [claude-opus-5-5]\n{groq}"
    ));
    let config = load_config(Some(&config_path), Some(tmp.path()), tmp.path()).expect("load");
    let app = create_app_with_upstream(config, listing_anthropic_and_codex());
    let reload = || async {
        json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/admin/reload")
                .header("authorization", "Bearer sk-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    };
    let sonnet = "anthropic/claude-sonnet-5-5";
    let opus = "anthropic/claude-opus-5-5";
    assert_eq!(post_model(&app, "/v1/messages", sonnet).await.0, 400);

    write(&format!(
        "providers:\n  anthropic:\n    allow: [claude-sonnet-5-5]\n{groq}"
    ));
    assert_eq!(reload().await.0, 200);

    assert_eq!(post_model(&app, "/v1/messages", sonnet).await.0, 200);
    assert_eq!(post_model(&app, "/v1/messages", opus).await.0, 400);
    assert_eq!(advertised_once(&app, sonnet).await, [sonnet]);

    // A config that would not load is refused whole, and the lists in force stay: an empty
    // list, a setting outside `providers:`, and a running Provider whose entry is gone, which
    // would otherwise lose its list while it still serves. The response quotes nothing from
    // the file, so it is compared whole.
    let unloadable = "failed to reload config: the config file does not load; see the relay log";
    for (rest, message) in [
        (
            format!("providers:\n  anthropic:\n    allow: []\n{groq}"),
            unloadable,
        ),
        (
            format!(
                "body-limit: lots\nproviders:\n  anthropic:\n    allow: [claude-opus-5-5]\n{groq}"
            ),
            unloadable,
        ),
        (
            "providers:\n  anthropic:\n    allow: [claude-opus-5-5]\n".to_string(),
            "failed to reload config: providers: groq serves until a restart and is gone from the \
             config; restart to remove it",
        ),
    ] {
        write(&rest);
        let (status, body) = reload().await;
        assert_eq!(status, 500, "{body}");
        assert_eq!(body["error"]["message"], message, "{rest}");
        assert_eq!(
            post_model(&app, "/v1/messages", sonnet).await.0,
            200,
            "{rest}"
        );
        assert_eq!(
            post_model(&app, "/v1/messages", opus).await.0,
            400,
            "{rest}"
        );
    }
}

/// A gateway can serve a Chat body's `models` as fallbacks when `model` fails (openrouter
/// does), and a configured Provider's body travels as the client wrote it: a fallback is a
/// model the request names.
#[tokio::test]
async fn a_fallback_list_must_name_allowed_models_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app = create_app_with_upstream(
        allowing(
            config_with_groq(tmp.path().to_path_buf()),
            "groq",
            &["llama-3.3-70b"],
        ),
        upstream.clone(),
    );
    let chat = |models: Value| {
        let app = app.clone();
        async move {
            json_response(
                app,
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-test")
                    .header("content-type", "application/json")
                    .header("content-length", "256")
                    .body(Body::from(
                        json!({
                            "model": "groq/llama-3.3-70b",
                            "models": models,
                            "messages": [{"role": "user", "content": "hi"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
        }
    };

    for models in [
        json!(["llama-3.1-8b"]),
        json!(["llama-3.3-70b", 7]),
        json!("llama-3.1-8b"),
    ] {
        let (status, body) = chat(models.clone()).await;
        assert_eq!(status, 400, "{models}: {body}");
        assert_eq!(body["error"]["type"], "model_not_allowed", "{models}");
    }
    assert!(
        upstream.calls().is_empty(),
        "a refused fallback reached the upstream"
    );

    let (status, body) = chat(json!(["llama-3.3-70b"])).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(upstream.calls()[0].body["models"], json!(["llama-3.3-70b"]));
}

#[tokio::test]
async fn a_fallback_list_on_a_provider_without_an_allow_list_travels_as_before() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "256")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "models": ["anything-at-all", 7],
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(
        upstream.calls()[0].body["models"],
        json!(["anything-at-all", 7])
    );
}

#[tokio::test]
async fn app_codex_count_tokens_is_unsupported() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app(config(tmp.path().to_path_buf()));

    // count_tokens is anthropic-only; a codex model answers 501 with the provider name.
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "256")
            .body(Body::from(
                json!({
                    "model": "codex/gpt-5.4",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 501);
    assert_eq!(body["error"]["provider"], "codex");
}

#[tokio::test]
async fn leftover_opencode_credentials_are_ignored_and_untouched() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Seed a leftover opencode token exactly as the removed provider wrote it.
    let opencode_dir = tmp.path().join("opencode");
    std::fs::create_dir_all(&opencode_dir).expect("opencode dir");
    std::fs::write(
        opencode_dir.join("opencode-acct.json"),
        serde_json::json!({
            "access_token": "sk-opencode",
            "refresh_token": "",
            "email": "opencode-acct",
            "type": "opencode",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write leftover opencode token");
    // Legacy flat-layout leftover, as the pre-migration layout wrote it.
    std::fs::write(
        tmp.path().join("opencode-legacy.json"),
        serde_json::json!({
            "access_token": "sk-opencode-legacy",
            "refresh_token": "",
            "email": "opencode-legacy",
            "type": "opencode",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write legacy leftover opencode token");

    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    // The leftover credential is inert: no account, no provider in admin output.
    let (status, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(accounts["providers"].get("opencode").is_none());
    // The leftovers must not be loaded into either surviving provider either.
    assert_eq!(accounts["providers"]["anthropic"]["account_count"], 0);
    assert_eq!(accounts["providers"]["codex"]["account_count"], 0);

    // ...and the files are left on disk for the operator to remove by hand.
    assert!(opencode_dir.join("opencode-acct.json").exists());
    assert!(tmp.path().join("opencode-legacy.json").exists());
}

#[tokio::test]
async fn app_enforces_configured_body_limit_and_invalid_json() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.body_limit = BodyLimit::Limited(10);
    let app = create_app(cfg);

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "64")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(body["error"]["message"], "request body too large");

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 411);
    assert_eq!(body["error"]["message"], "missing content-length");

    let mut cfg = config(tmp.path().to_path_buf());
    cfg.body_limit = BodyLimit::Limited(DEFAULT_BODY_LIMIT_BYTES);
    let app = create_app(cfg);
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "72")
            .body(Body::from(
                b"{\"model\":\"sonnet\",\"messages\":[{\"role\":\"user\",\"content\":\"bad\njson\"}]}".to_vec(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["message"], "invalid JSON body");
}

/// A JSON body of exactly `size` bytes, valid, with `messages` empty so the relay's own
/// validation answers if the bytes are ever read. `messages: []` is what keeps these probes
/// off the upstream.
fn padded_body(size: usize) -> Vec<u8> {
    let mut body = String::from(r#"{"model":"m","messages":[]}"#);
    assert!(size >= body.len(), "{size} is too small to be this body");
    body.push_str(&" ".repeat(size - body.len()));
    body.into_bytes()
}

/// POST one of those bodies to `uri`, declaring its true length, and return the raw text.
/// Raw rather than JSON because the extractor's rejection is plain text, and asking for JSON
/// there panics before any assertion runs — which is how the first version of this test
/// failed for the wrong reason.
async fn post_padded(app: axum::Router, uri: &str, size: usize) -> (u16, String) {
    let body = padded_body(size);
    let (status, _, text) = raw_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", body.len().to_string())
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    (status, text)
}

/// The regression this pins: `body-limit` never reached axum's body buffering, so the
/// extractor applied its own 2 MiB default to a body the operator had explicitly allowed,
/// before any handler ran.
#[tokio::test]
async fn a_body_above_the_extractor_default_still_reaches_the_handler() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.body_limit = BodyLimit::Limited(DEFAULT_BODY_LIMIT_BYTES);
    let app = create_app(cfg);

    // Past axum's 2 MiB default. The relay's own validation answering is the proof the bytes
    // were read: a limit inside the extractor would have produced its own 413 first.
    let (status, body) = post_padded(app, "/v1/chat/completions", 3 * 1024 * 1024).await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("messages is required"),
        "the extractor answered instead of the handler: {body}"
    );
}

/// The half the test above cannot see, and the more important one.
///
/// A bare `413` says nothing about *which* limit produced it, so a fix that took
/// `max(configured, 2 MiB)` — or one that limited only the first `/v1` nest — would leave
/// the reported bug alive and every test above still green. This pins the boundary itself,
/// on a limit nowhere near any default, and on both mounts a client can arrive through.
/// `README.md` documents `http://host:port/v1` as the base URL, which is how an Anthropic
/// SDK reaches `/v1/v1/messages`: the second nest is not a curiosity.
#[tokio::test]
async fn the_extractor_enforces_the_configured_limit_on_every_mount() {
    const LIMIT: usize = 1024;
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.body_limit = BodyLimit::Limited(LIMIT as u64);
    let app = create_app(cfg);

    // Every nested POST route, on both mounts. Four of the eight was enough to catch the
    // mutations above, but not enough to pin what AC-3 claims: splitting the router so that
    // `/responses` and `/messages/count_tokens` lose the layer left all 470 tests green.
    for uri in [
        "/v1/chat/completions",
        "/v1/messages",
        "/v1/responses",
        "/v1/messages/count_tokens",
        "/v1/v1/chat/completions",
        "/v1/v1/messages",
        "/v1/v1/responses",
        "/v1/v1/messages/count_tokens",
    ] {
        // At the limit the bytes are read and the relay's own validation answers, which is a
        // 400 for this body. Pinned exactly rather than as "not 413": a 401 or a 404 would
        // satisfy the weaker form while saying nothing about the limit.
        let (at, body) = post_padded(app.clone(), uri, LIMIT).await;
        assert_eq!(
            at, 400,
            "{uri} did not read a body of exactly the configured limit: {body}"
        );

        // One byte more is turned away by the extractor, so the handler's message must not
        // appear: if it does, the configured number was not what bound the read.
        let (over, body) = post_padded(app.clone(), uri, LIMIT + 1).await;
        assert_eq!(over, 413, "{uri} at limit + 1: {body}");
        assert!(
            !body.contains("request body too large"),
            "{uri} was bound by the handler, not by the configured limit: {body}"
        );
    }
}

#[tokio::test]
async fn cors_allows_remote_origins() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app(config(tmp.path().to_path_buf()));

    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("OPTIONS")
                .uri("/v1/messages")
                .header("origin", "https://client.example.com")
                .header("access-control-request-method", "POST")
                .header(
                    "access-control-request-headers",
                    "authorization,content-type",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("response");

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        axum::http::HeaderValue::from_static("*")
    );
}

#[tokio::test]
async fn v1_routes_rate_limit_by_client() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app(config(tmp.path().to_path_buf()));

    for _ in 0..60 {
        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("GET")
                .uri("/v1/models")
                .header("authorization", "Bearer sk-test")
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
    }

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("authorization", "Bearer sk-test")
            .header("x-forwarded-for", "203.0.113.10")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 429);
    assert_eq!(body["error"]["message"], "too many requests");
}

#[tokio::test]
async fn messages_route_forwards_anthropic_account_with_resolved_model() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["content"][0]["text"], "pong");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["model"], "claude-sonnet-4-6");
    assert_eq!(calls[0].account.token.access_token, "anthropic-access");
}

/// A vendor that answers each anthropic call from a script, and keeps what it was sent.
///
/// The script returns a status and a body. A 200 body is a whole message; when the relay
/// asked for a stream, it is sent as that message's own events. On the message, `"cut":
/// true` ends the stream before the vendor says it is finished, and `"chunk": n` sends the
/// stream `n` bytes at a time instead of one event at a time.
type Script = dyn Fn(&UpstreamRequest, usize) -> (u16, Value) + Send + Sync;

struct ThreadUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
    script: Box<Script>,
}

impl ThreadUpstream {
    fn new(
        script: impl Fn(&UpstreamRequest, usize) -> (u16, Value) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            script: Box::new(script),
        })
    }

    /// A vendor with threads that answers every call `pong`, each reply under its own id.
    fn answering() -> Arc<Self> {
        Self::new(|_, call| (200, reply(call)))
    }

    /// A vendor that takes no thread: what it answers a `thread` whose beta it was not
    /// told of.
    fn without_threads() -> Arc<Self> {
        Self::new(|request, call| {
            if request.threading == Threading::Plain {
                (200, reply(call))
            } else {
                (400, no_threads())
            }
        })
    }

    fn calls(&self) -> Vec<UpstreamRequest> {
        self.calls.lock().expect("calls lock").clone()
    }

    /// How each call went out: `create`, `continue`, or `plain`.
    fn labels(&self) -> Vec<&'static str> {
        self.calls()
            .iter()
            .map(|call| call.threading.label())
            .collect()
    }

    fn answer(&self, request: UpstreamRequest) -> (u16, Value) {
        let mut calls = self.calls.lock().expect("calls lock");
        calls.push(request);
        (self.script)(calls.last().expect("a call"), calls.len())
    }
}

/// The `n`th reply of a vendor: `pong`, finished, stored.
fn reply(n: usize) -> Value {
    json!({
        "id": format!("msg_{n}"),
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [{"type": "text", "text": "pong"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })
}

/// An error in the shape the vendor's API answers with.
fn vendor_error(kind: &str, message: &str, code: Option<&str>) -> Value {
    let mut error = json!({"type": kind, "message": message});
    if let Some(code) = code {
        error["details"] = json!({"error_code": code});
    }
    json!({"type": "error", "error": error})
}

/// What the vendor answers a `thread` it was not told to expect.
fn no_threads() -> Value {
    vendor_error(
        "invalid_request_error",
        "thread: Extra inputs are not permitted",
        None,
    )
}

/// A whole message as the events a stream carries it in.
fn as_events(message: &Value) -> Vec<String> {
    let event = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let mut events = vec![event(
        "message_start",
        json!({"type": "message_start", "message": {
            "id": message["id"], "type": "message", "role": "assistant", "content": [],
            "model": message["model"], "usage": {"input_tokens": 1, "output_tokens": 0}
        }}),
    )];
    for (index, block) in message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let (start, delta) = match block["type"].as_str() {
            Some("tool_use") => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
            ),
            Some("thinking") => (
                json!({"type": "thinking", "thinking": ""}),
                json!({"type": "thinking_delta", "thinking": block["thinking"]}),
            ),
            _ => (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": block["text"]}),
            ),
        };
        events.push(event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": start}),
        ));
        events.push(event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        ));
        events.push(event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
    }
    if message["cut"] != true {
        events.push(event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": message["stop_reason"]},
                "usage": {"output_tokens": 1}}),
        ));
        events.push(event("message_stop", json!({"type": "message_stop"})));
    }
    events
}

impl UpstreamClient for ThreadUpstream {
    fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture {
        let (status, body) = self.answer(request);
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::from_u16(status).expect("status"),
                body,
            })
        })
    }

    fn anthropic_messages_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        let (status, body) = self.answer(request);
        let chunks: Vec<Vec<u8>> = if status != 200 {
            vec![body.to_string().into_bytes()]
        } else if let Some(size) = body["chunk"].as_u64() {
            let size = usize::try_from(size).expect("chunk size");
            as_events(&body)
                .concat()
                .into_bytes()
                .chunks(size)
                .map(<[u8]>::to_vec)
                .collect()
        } else {
            as_events(&body)
                .into_iter()
                .map(String::into_bytes)
                .collect()
        };
        Box::pin(async move {
            Ok(UpstreamSseResponse {
                status: axum::http::StatusCode::from_u16(status).expect("status"),
                retry_hint: None,
                quota: None,
                body: Box::pin(futures_util::stream::iter(
                    chunks.into_iter().map(|chunk| Ok(Bytes::from(chunk))),
                )),
            })
        })
    }

    fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        Box::pin(async move { Ok(FetchedModels::new(Vec::new())) })
    }
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        Box::pin(async { anyhow::bail!("no cli version source") })
    }
}

fn pool_account(dir: &Path, email: &str) {
    save_token(
        dir,
        &TokenData {
            access_token: format!("access-{email}"),
            refresh_token: format!("refresh-{email}"),
            email: email.to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: format!("uuid-{email}"),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
}

const THE_ACCOUNT: &str = "anthropic@example.com";

/// A relay with one anthropic Account in front of `upstream`.
fn threaded_app(upstream: Arc<ThreadUpstream>) -> (axum::Router, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    pool_account(tmp.path(), THE_ACCOUNT);
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);
    (app, tmp)
}

/// One request of a harness: the whole body it would send, in the session it names, if
/// it names one.
async fn harness_with(
    app: &axum::Router,
    session: Option<&str>,
    body: Value,
    headers: &[(&str, &str)],
) -> (u16, String) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", "1");
    if let Some(session) = session {
        request = request.header("x-claude-code-session-id", session);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let (status, _, text) = raw_response(
        app.clone(),
        request.body(Body::from(body.to_string())).unwrap(),
    )
    .await;
    (status, text)
}

async fn harness(app: &axum::Router, session: &str, body: Value) -> (u16, String) {
    harness_with(app, Some(session), body, &[]).await
}

/// A harness body: these messages, streamed or not.
fn asking(messages: Value, stream: bool) -> Value {
    let mut body = json!({"model": "claude-sonnet-4-6", "stream": stream});
    body["messages"] = messages;
    body
}

/// A conversation as a harness resends it: `turns` user messages, each earlier one
/// followed by the `pong` the vendor answered.
fn conversation(turns: usize) -> Value {
    let mut messages = Vec::new();
    for turn in 1..=turns {
        if turn > 1 {
            messages.push(json!({"role": "assistant", "content": "pong"}));
        }
        messages.push(json!({"role": "user", "content": format!("turn {turn}")}));
    }
    Value::Array(messages)
}

/// The reply `id` continued, and the index of the first message the vendor does not hold.
fn continuing(id: &str, from: usize) -> Threading {
    Threading::Continue {
        previous_message_id: id.to_string(),
        from,
    }
}

/// What the Account's record says of its requests: counted, served, failed, and whether
/// it is on Cooldown.
async fn record(app: &axum::Router) -> (i64, i64, i64, bool) {
    let account = listed(app.clone(), "anthropic", THE_ACCOUNT).await;
    let count = |field: &str| account[field].as_i64().expect("a counter");
    (
        count("totalRequests"),
        count("totalSuccesses"),
        count("totalFailures"),
        account["cooldownUntil"] != 0.0,
    )
}

/// A client cannot thread through the relay: a thread lives on one Account, and only the
/// relay knows which Account serves a conversation. It is told so in the vendor's own
/// words, before any Account is chosen, and the SDK helpers that read those words send the
/// conversation whole.
#[tokio::test]
async fn a_clients_own_thread_is_answered_before_any_account() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());
    let asked = |thread: Value| {
        let mut body = asking(conversation(1), false);
        body["thread"] = thread;
        body
    };

    for thread in [
        json!({"type": "create"}),
        json!({"type": "continue", "previous_message_id": "msg_1"}),
    ] {
        let (status, body) = harness(&app, "conv", asked(thread)).await;
        let body: Value = serde_json::from_str(&body).expect("json");

        assert_eq!(status, 400);
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(
            body["error"]["details"]["error_code"],
            "thread_unsupported_request"
        );
    }
    assert!(upstream.calls().is_empty());
    assert_eq!(record(&app).await, (0, 0, 0, false));

    // The same request without the field is served, and so is one that names no thread.
    for body in [asking(conversation(1), false), asked(Value::Null)] {
        let (status, text) = harness(&app, "conv", body).await;
        assert_eq!(status, 200, "{text}");
    }
    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.body.get("thread").is_none()));
}

/// Threads are the anthropic Upstream's. A `thread` field bound for any other Provider is
/// that request's own business.
#[tokio::test]
async fn a_thread_field_bound_for_another_provider_is_left_alone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "max_tokens": 16,
                    "messages": [{"role": "user", "content": "hi"}],
                    "thread": {"type": "create"}
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(upstream.calls().len(), 1);
}

#[tokio::test]
async fn a_conversation_opens_a_thread_then_continues_it() {
    for stream in [false, true] {
        let upstream = ThreadUpstream::answering();
        let (app, _tmp) = threaded_app(upstream.clone());

        for turns in 1..=3 {
            let (status, body) = harness(&app, "conv", asking(conversation(turns), stream)).await;
            assert_eq!(status, 200, "{body}");
        }

        let calls = upstream.calls();
        // Each continue names the reply before it, and says where what is new begins.
        assert_eq!(
            calls
                .iter()
                .map(|call| call.threading.clone())
                .collect::<Vec<_>>(),
            [
                Threading::Create,
                continuing("msg_1", 2),
                continuing("msg_2", 4)
            ],
            "stream={stream}"
        );
        // The conversation crosses the seam whole each time: what is sent of it is the
        // Upstream client's to write.
        for (call, turns) in calls.iter().zip(1..) {
            assert_eq!(call.body["messages"], conversation(turns));
        }
        assert_eq!(record(&app).await, (3, 3, 0, false));
    }
}

/// A client that names no session is still one conversation: the thread is found by what
/// the conversation is, not by a key that moves as its opening grows.
#[tokio::test]
async fn a_client_that_names_no_session_continues_from_its_second_turn() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());

    for turns in 1..=3 {
        let body = asking(conversation(turns), false);
        assert_eq!(harness_with(&app, None, body, &[]).await.0, 200);
    }

    assert_eq!(upstream.labels(), ["create", "continue", "continue"]);
}

/// A stream arrives in pieces that end anywhere. The reply is the same reply.
#[tokio::test]
async fn a_reply_streamed_in_small_pieces_is_continued_from() {
    for size in [1, 7, 64] {
        let upstream = ThreadUpstream::new(move |_, call| {
            let mut message = reply(call);
            message["chunk"] = json!(size);
            (200, message)
        });
        let (app, _tmp) = threaded_app(upstream.clone());

        let (status, first) = harness(&app, "conv", asking(conversation(1), true)).await;
        assert_eq!(status, 200);
        assert!(
            first.contains("pong") && first.contains("message_stop"),
            "{first}"
        );
        assert_eq!(
            harness(&app, "conv", asking(conversation(2), true)).await.0,
            200
        );

        assert_eq!(upstream.labels(), ["create", "continue"], "size={size}");
    }
}

/// The spec's goal, as one comparison: with threads and without them, a client receives
/// the same thing.
#[tokio::test]
async fn a_thread_changes_nothing_a_client_receives() {
    let tool_call = |_: &UpstreamRequest, call: usize| {
        let mut message = reply(call);
        if call == 2 {
            message["content"] = json!([
                {"type": "text", "text": "looking"},
                {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"cmd": "ls"}}
            ]);
            message["stop_reason"] = json!("tool_use");
        }
        (200, message)
    };
    for stream in [false, true] {
        let mut received = Vec::new();
        for threads in [true, false] {
            let upstream = ThreadUpstream::new(tool_call);
            let tmp = tempfile::tempdir().expect("tempdir");
            pool_account(tmp.path(), THE_ACCOUNT);
            let mut settings = config(tmp.path().to_path_buf());
            settings.cloaking.message_threads = threads;
            let app = create_app_with_upstream(settings, upstream.clone());

            // The third turn repeats the tool call the second was answered with.
            let mut third = conversation(2);
            let messages = third.as_array_mut().expect("messages");
            messages.push(json!({"role": "assistant", "content": [
                {"type": "text", "text": "looking"},
                {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"cmd": "ls"}}
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "a b c"}
            ]}));
            let mut answers = Vec::new();
            for messages in [conversation(1), conversation(2), third] {
                let request = axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("authorization", "Bearer sk-test")
                    .header("content-type", "application/json")
                    .header("content-length", "1")
                    .header("x-claude-code-session-id", "conv")
                    .body(Body::from(asking(messages, stream).to_string()))
                    .unwrap();
                // Status, headers and body: everything a client can read.
                answers.push(raw_response(app.clone(), request).await);
            }
            let expected = if threads { "continue" } else { "plain" };
            assert_eq!(upstream.labels()[1..], [expected, expected]);
            received.push(answers);
        }
        assert_eq!(received[0], received[1], "stream={stream}");
    }
}

/// Whatever a vendor answers a create with, short of an expired token or a rate limit, may
/// be about the thread, in words that change. The relay reads none of them: it sends the
/// turn plain, and the client gets the answer to that.
#[tokio::test]
async fn a_create_the_vendor_declines_is_sent_again_plain() {
    let declines = [
        (400, no_threads()),
        // No word of it names a thread.
        (
            400,
            vendor_error(
                "invalid_request_error",
                "This credential is only authorized for use with Claude Code.",
                None,
            ),
        ),
        (
            403,
            vendor_error(
                "permission_error",
                "This beta is not enabled for this account.",
                None,
            ),
        ),
    ];
    for (status, error) in declines {
        for stream in [false, true] {
            let error = error.clone();
            let upstream = ThreadUpstream::new(move |request, call| {
                if request.threading == Threading::Plain {
                    (200, reply(call))
                } else {
                    (status, error.clone())
                }
            });
            let (app, _tmp) = threaded_app(upstream.clone());

            let (first, body) = harness(&app, "conv", asking(conversation(1), stream)).await;
            assert_eq!(
                first, 200,
                "the client must not see the relay's own thread: {body}"
            );
            assert_eq!(upstream.labels(), ["create", "plain"], "stream={stream}");
            assert_eq!(upstream.calls()[1].body["messages"], conversation(1));

            // The conversation stays plain: the vendor is not offered what it declined.
            assert_eq!(
                harness(&app, "conv", asking(conversation(2), stream))
                    .await
                    .0,
                200
            );
            assert_eq!(upstream.labels(), ["create", "plain", "plain"]);
            // Two turns, two outcomes: the declined attempt is no request of the client's.
            assert_eq!(record(&app).await, (2, 2, 0, false), "status={status}");
        }
    }
}

/// The beta a thread needs is retired one day. After that a vendor declines every
/// conversation's first request, and the relay stops asking.
#[tokio::test]
async fn a_vendor_that_stopped_taking_threads_is_not_asked_for_every_conversation() {
    let upstream = ThreadUpstream::without_threads();
    let (app, _tmp) = threaded_app(upstream.clone());
    let opening = |text: &str| asking(json!([{"role": "user", "content": text}]), true);

    for session in ["one", "two", "three"] {
        assert_eq!(harness(&app, session, opening(session)).await.0, 200);
    }
    for session in ["four", "five"] {
        assert_eq!(harness(&app, session, opening(session)).await.0, 200);
    }

    assert_eq!(
        upstream.labels(),
        [
            "create", "plain", "create", "plain", "create", "plain", "plain", "plain"
        ]
    );
}

/// A Pool can hold an Account the vendor takes no thread for beside one it does. What the
/// first declines is the first's: it rests alone, and the other is still asked.
#[tokio::test]
async fn what_one_account_declines_is_not_held_against_another() {
    let upstream = ThreadUpstream::new(|request, call| {
        let without = request.account.token.email == "alice@example.com";
        if without && request.threading != Threading::Plain {
            (
                403,
                vendor_error(
                    "permission_error",
                    "This beta is not enabled for this account.",
                    None,
                ),
            )
        } else {
            (200, reply(call))
        }
    });
    let tmp = tempfile::tempdir().expect("tempdir");
    pool_account(tmp.path(), "alice@example.com");
    pool_account(tmp.path(), "bob@example.com");
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let opening = |text: &str| asking(json!([{"role": "user", "content": text}]), false);
    let alice = |action: &'static str| {
        toggle(
            app.clone(),
            action,
            json!({"account": "alice@example.com"}),
            Some("sk-test"),
        )
    };

    // Three conversations open on alice, and each is declined and served plain.
    for session in ["one", "two", "three"] {
        assert_eq!(harness(&app, session, opening(session)).await.0, 200);
    }
    // With alice out of the Pool, bob is asked, and takes the thread.
    assert_eq!(alice("disable").await.0, 200);
    for turns in 1..=2 {
        assert_eq!(
            harness(&app, "four", asking(conversation(turns), false))
                .await
                .0,
            200
        );
    }
    // Back in the Pool, alice rests: her next conversation is not offered as a thread.
    assert_eq!(alice("enable").await.0, 200);
    assert_eq!(harness(&app, "five", opening("five")).await.0, 200);

    let calls = upstream.calls();
    let served: Vec<(&str, &str)> = calls
        .iter()
        .map(|call| (&call.account.token.email[..1], call.threading.label()))
        .collect();
    assert_eq!(
        served,
        [
            ("a", "create"),
            ("a", "plain"),
            ("a", "create"),
            ("a", "plain"),
            ("a", "create"),
            ("a", "plain"),
            ("b", "create"),
            ("b", "continue"),
            ("a", "plain"),
        ]
    );
}

/// The thread is gone or busy, which says nothing against the conversation: it is sent
/// whole and opens another.
#[tokio::test]
async fn a_continue_whose_thread_is_gone_is_sent_again_as_a_create() {
    let gone = [
        (404, "not_found_error", "thread_not_found"),
        (400, "invalid_request_error", "thread_already_continued"),
        (400, "invalid_request_error", "thread_continue_in_flight"),
    ];
    for (status, kind, code) in gone {
        for stream in [false, true] {
            let upstream = ThreadUpstream::new(move |_, call| {
                if call == 2 {
                    (status, vendor_error(kind, "thread: no", Some(code)))
                } else {
                    (200, reply(call))
                }
            });
            let (app, _tmp) = threaded_app(upstream.clone());

            for turns in 1..=3 {
                let (status, body) =
                    harness(&app, "conv", asking(conversation(turns), stream)).await;
                assert_eq!(
                    status, 200,
                    "the client gets the answer to the create: {body}"
                );
            }

            // The create that answered the second turn opened a thread, and the third
            // turn continues it.
            let calls = upstream.calls();
            assert_eq!(
                upstream.labels(),
                ["create", "continue", "create", "continue"],
                "{code}"
            );
            assert_eq!(calls[2].body["messages"], conversation(2));
            assert_eq!(calls[3].threading, continuing("msg_3", 4));
            assert_eq!(record(&app).await, (3, 3, 0, false));
        }
    }
}

/// The vendor took the conversation whole and will not take it continued: a field it holds
/// fixed that the relay does not, a limit a continue counts differently. It would decline
/// the next continue the same way, so the conversation goes on plain.
#[tokio::test]
async fn a_continue_declined_for_what_it_carries_leaves_the_conversation_plain() {
    let declines = [
        (
            400,
            vendor_error(
                "invalid_request_error",
                "thread: the request does not match the thread it continues",
                Some("thread_fingerprint_mismatch"),
            ),
        ),
        (
            400,
            vendor_error(
                "invalid_request_error",
                "thread: this request cannot be threaded",
                Some("thread_unsupported_request"),
            ),
        ),
        // The vendor names no thread in it. A continue is the relay's own shape all the same.
        (
            400,
            vendor_error(
                "invalid_request_error",
                "A maximum of 4 blocks with cache_control may be provided. Found 5.",
                None,
            ),
        ),
        (403, vendor_error("permission_error", "not allowed", None)),
    ];
    for (status, error) in declines {
        for stream in [false, true] {
            let error = error.clone();
            let upstream = ThreadUpstream::new(move |request, call| {
                if matches!(request.threading, Threading::Continue { .. }) {
                    (status, error.clone())
                } else {
                    (200, reply(call))
                }
            });
            let (app, _tmp) = threaded_app(upstream.clone());

            for turns in 1..=3 {
                let (status, body) =
                    harness(&app, "conv", asking(conversation(turns), stream)).await;
                assert_eq!(status, 200, "{body}");
            }

            assert_eq!(upstream.labels(), ["create", "continue", "plain", "plain"]);
            assert_eq!(upstream.calls()[2].body["messages"], conversation(2));
            assert_eq!(record(&app).await, (3, 3, 0, false), "status={status}");
        }
    }
}

/// Only a continue asks the vendor for what it holds, so a fault of the vendor's on one may
/// be the thread's: the turn is sent again plain. A fault is not the vendor declining,
/// though, and says nothing of the next turn, which is offered as a thread again.
#[tokio::test]
async fn a_vendor_fault_on_a_continue_is_answered_plain_and_held_against_nothing() {
    for stream in [false, true] {
        let upstream = ThreadUpstream::new(|request, call| {
            if matches!(request.threading, Threading::Continue { .. }) {
                (
                    500,
                    vendor_error("api_error", "Internal server error", None),
                )
            } else {
                (200, reply(call))
            }
        });
        let (app, _tmp) = threaded_app(upstream.clone());

        for turns in 1..=4 {
            let (status, body) = harness(&app, "conv", asking(conversation(turns), stream)).await;
            assert_eq!(status, 200, "{body}");
        }

        assert_eq!(
            upstream.labels(),
            ["create", "continue", "plain", "create", "continue", "plain"],
            "stream={stream}"
        );
        assert_eq!(upstream.calls()[2].body["messages"], conversation(2));
        assert_eq!(record(&app).await, (4, 4, 0, false));
    }
}

/// A rate limit is the Account's, whatever the request carried. It costs the Account its
/// health and moves the request to the next one, as for any request; it is not answered by
/// sending the turn again to the Account that is limited.
#[tokio::test]
async fn a_rate_limit_on_a_continue_is_the_accounts_and_fails_over() {
    for stream in [false, true] {
        let upstream = ThreadUpstream::new(|request, call| {
            if matches!(request.threading, Threading::Continue { .. }) {
                (
                    429,
                    vendor_error(
                        "rate_limit_error",
                        "This request would exceed a limit.",
                        None,
                    ),
                )
            } else {
                (200, reply(call))
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        pool_account(tmp.path(), "alice@example.com");
        pool_account(tmp.path(), "bob@example.com");
        let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

        assert_eq!(
            harness(&app, "conv", asking(conversation(1), stream))
                .await
                .0,
            200
        );
        assert_eq!(
            harness(&app, "conv", asking(conversation(2), stream))
                .await
                .0,
            200
        );

        let calls = upstream.calls();
        let owner = calls[0].account.token.email.clone();
        assert_eq!(
            upstream.labels(),
            ["create", "continue", "create"],
            "stream={stream}"
        );
        assert_eq!(calls[1].account.token.email, owner);
        assert_ne!(calls[2].account.token.email, owner);
        let limited = listed(app.clone(), "anthropic", &owner).await;
        assert_ne!(limited["cooldownUntil"], 0.0, "{limited}");
        assert_eq!(limited["totalFailures"], 1);
    }
}

/// An error the client made is answered the same however the turn is sent. The client gets
/// it unchanged after one plain try, and it says nothing against threads.
#[tokio::test]
async fn an_error_that_is_the_clients_reaches_it_and_ends_nothing() {
    for stream in [false, true] {
        let error = vendor_error("invalid_request_error", "max_tokens: Field required", None);
        let sent = error.clone();
        let upstream = ThreadUpstream::new(move |_, _| (400, sent.clone()));
        let (app, _tmp) = threaded_app(upstream.clone());

        for _ in 0..4 {
            let (status, body) = harness(&app, "conv", asking(conversation(1), stream)).await;
            assert_eq!(status, 400);
            assert_eq!(serde_json::from_str::<Value>(&body).expect("json"), error);
        }

        // Four errors of the client's rested nothing and marked nothing plain: each turn
        // is still offered as a thread first.
        assert_eq!(
            upstream.labels(),
            ["create", "plain"].repeat(4),
            "stream={stream}"
        );
        // One outcome a request, and a malformed request is no fault of the Account's.
        assert_eq!(record(&app).await, (4, 0, 4, false));
    }
}

/// The same on a later turn: the error is the client's, and the next try is threaded again.
#[tokio::test]
async fn a_clients_own_error_on_a_later_turn_does_not_end_threading() {
    for stream in [false, true] {
        let upstream = ThreadUpstream::new(|request, call| {
            let bad = request.body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .is_some_and(|message| message["content"] == "turn 2");
            if bad {
                (
                    400,
                    vendor_error(
                        "invalid_request_error",
                        "messages: image exceeds 5 MB",
                        None,
                    ),
                )
            } else {
                (200, reply(call))
            }
        });
        let (app, _tmp) = threaded_app(upstream.clone());
        // The second turn as the client first sends it, and as it sends it again.
        let mut smaller = conversation(2);
        smaller[2]["content"] = json!("turn 2, smaller");

        assert_eq!(
            harness(&app, "conv", asking(conversation(1), stream))
                .await
                .0,
            200
        );
        for _ in 0..3 {
            let (status, body) = harness(&app, "conv", asking(conversation(2), stream)).await;
            assert_eq!(status, 400);
            assert!(body.contains("image exceeds 5 MB"), "{body}");
        }
        assert_eq!(harness(&app, "conv", asking(smaller, stream)).await.0, 200);

        assert_eq!(
            upstream.labels(),
            [
                "create", "continue", "plain", "create", "plain", "create", "plain", "create"
            ]
        );
    }
}

#[tokio::test]
async fn a_cache_marker_that_moved_does_not_end_the_thread() {
    // A harness marks the end of what it wants cached, and moves the mark every turn.
    let marked =
        |text: &str| json!({"type": "text", "text": text, "cache_control": {"type": "ephemeral"}});
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());

    let first = json!([{"role": "user", "content": [marked("one")]}]);
    let second = json!([
        {"role": "user", "content": [{"type": "text", "text": "one"}]},
        {"role": "assistant", "content": [marked("pong")]},
        {"role": "user", "content": [marked("two")]}
    ]);
    assert_eq!(harness(&app, "conv", asking(first, false)).await.0, 200);
    assert_eq!(harness(&app, "conv", asking(second, false)).await.0, 200);

    assert_eq!(upstream.calls()[1].threading, continuing("msg_1", 2));
}

#[tokio::test]
async fn a_reply_repeated_with_or_without_its_thinking_continues() {
    let thinking = json!({"type": "thinking", "thinking": "hm", "signature": "sig"});
    for keeps_thinking in [true, false] {
        let block = thinking.clone();
        let upstream = ThreadUpstream::new(move |_, call| {
            let mut message = reply(call);
            message["content"] = json!([block, {"type": "text", "text": "pong"}]);
            (200, message)
        });
        let (app, _tmp) = threaded_app(upstream.clone());

        let mut repeated = vec![json!({"type": "text", "text": "pong"})];
        if keeps_thinking {
            repeated.insert(0, thinking.clone());
        }
        let second = json!([
            {"role": "user", "content": "turn 1"},
            {"role": "assistant", "content": repeated},
            {"role": "user", "content": "turn 2"}
        ]);
        assert_eq!(
            harness(&app, "conv", asking(conversation(1), true)).await.0,
            200
        );
        assert_eq!(harness(&app, "conv", asking(second, true)).await.0, 200);

        assert_eq!(
            upstream.labels(),
            ["create", "continue"],
            "keeps_thinking={keeps_thinking}"
        );
    }
}

/// Claude Code writes a billing-header block of its own into `system`, a new one for every
/// request. It names the request to the Classifier and says nothing to the model, so
/// it is no change of `system`.
#[tokio::test]
async fn a_billing_block_that_changes_every_request_does_not_end_the_thread() {
    let own = |n: usize| {
        json!({"type": "text", "text": format!(
            "x-anthropic-billing-header: cc_version=2.1.322.6ba; cc_entrypoint=cli; cch=0000{n};"
        )})
    };
    let persona = json!({"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."});
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());

    for turns in 1..=2 {
        let mut body = asking(conversation(turns), true);
        body["system"] = json!([own(turns), persona]);
        assert_eq!(harness(&app, "conv", body).await.0, 200);
    }

    assert_eq!(upstream.labels(), ["create", "continue"]);
}

/// One edit to a harness body.
type Change = Box<dyn Fn(&mut Value)>;
/// One way a vendor's reply is not a stored turn.
type Spoil = Box<dyn Fn(&mut Value) + Send + Sync>;

/// A client that changed what the thread already holds gets a create, never a continue that
/// would quietly serve the old text or the old instruction.
#[tokio::test]
async fn a_changed_conversation_creates_instead_of_continuing() {
    let grown = |change: &dyn Fn(&mut Value)| {
        let mut body = asking(conversation(2), false);
        change(&mut body);
        body
    };
    let tool = |name: &str| json!([{"name": name, "description": "d", "input_schema": {"type": "object"}}]);
    let changes: [(&str, Change, Change); 7] = [
        (
            "system",
            Box::new(|body| body["system"] = json!("reply in english")),
            Box::new(|body| body["system"] = json!("reply in french")),
        ),
        (
            "tools",
            Box::new(move |body| body["tools"] = tool("Bash")),
            Box::new(move |body| body["tools"] = tool("Read")),
        ),
        (
            "thinking",
            Box::new(|_| {}),
            Box::new(|body| body["thinking"] = json!({"type": "enabled", "budget_tokens": 2048})),
        ),
        (
            "context_management",
            Box::new(|_| {}),
            Box::new(|body| body["context_management"] = json!({"edits": []})),
        ),
        (
            "the reply",
            Box::new(|_| {}),
            Box::new(|body| body["messages"][1]["content"] = json!("something else entirely")),
        ),
        (
            "an earlier message",
            Box::new(|_| {}),
            Box::new(|body| body["messages"][0]["content"] = json!("turn 1, edited")),
        ),
        (
            "the model",
            Box::new(|_| {}),
            Box::new(|body| body["model"] = json!("claude-opus-4-7")),
        ),
    ];
    for (what, as_created, as_changed) in changes {
        for stream in [false, true] {
            let upstream = ThreadUpstream::answering();
            let (app, _tmp) = threaded_app(upstream.clone());
            let streamed = |mut body: Value| {
                body["stream"] = json!(stream);
                body
            };
            let opening = || {
                let mut body = asking(conversation(1), false);
                as_created(&mut body);
                streamed(body)
            };

            // The same fixed fields on the opening and on its growth continue...
            assert_eq!(harness(&app, "conv", opening()).await.0, 200);
            assert_eq!(
                harness(&app, "conv", streamed(grown(&*as_created))).await.0,
                200
            );
            // ...and the same growth with the change in it starts over.
            let altered = grown(&|body| {
                as_created(body);
                as_changed(body);
            });
            assert_eq!(harness(&app, "other", opening()).await.0, 200);
            assert_eq!(harness(&app, "other", streamed(altered)).await.0, 200);

            assert_eq!(
                upstream.labels(),
                ["create", "continue", "create", "create"],
                "changed {what}, stream={stream}"
            );
        }
    }
}

#[tokio::test]
async fn a_tool_call_on_a_continue_comes_back_under_the_clients_name() {
    for stream in [false, true] {
        // The vendor knows the tool by the name the relay masked it to.
        let masked = Arc::new(Mutex::new(String::new()));
        let seen = masked.clone();
        let upstream = ThreadUpstream::new(move |request, call| {
            let name = request.body["tools"][0]["name"].as_str().expect("a tool");
            *seen.lock().expect("name lock") = name.to_string();
            let mut message = reply(call);
            message["content"] = json!([{
                "type": "tool_use",
                "id": format!("toolu_{call}"),
                "name": name,
                "input": {"city": "Paris"}
            }]);
            message["stop_reason"] = json!("tool_use");
            (200, message)
        });
        let (app, _tmp) = threaded_app(upstream.clone());
        let tools = json!([{
            "name": "get_weather",
            "description": "Weather for a city",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
        }]);
        let with_tools = |messages: Value| {
            let mut body = asking(messages, stream);
            body["tools"] = tools.clone();
            body
        };

        let opening = json!([{"role": "user", "content": "weather in Paris"}]);
        let (status, first) = harness(&app, "conv", with_tools(opening)).await;
        assert_eq!(status, 200);
        assert!(first.contains("get_weather"), "{first}");
        let masked = masked.lock().expect("name lock").clone();
        assert_ne!(masked, "get_weather", "the name was not masked");

        let grown = json!([
            {"role": "user", "content": "weather in Paris"},
            {"role": "assistant", "content": [{
                "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}
            }]},
            {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "toolu_1", "content": "12C cloudy"
            }]}
        ]);
        let (status, second) = harness(&app, "conv", with_tools(grown)).await;

        assert_eq!(status, 200);
        assert_eq!(upstream.labels(), ["create", "continue"], "stream={stream}");
        assert!(
            second.contains("get_weather") && !second.contains(&masked),
            "a continue's tool call leaked the masked name: {second}"
        );
    }
}

#[tokio::test]
async fn a_turn_the_vendor_did_not_store_is_not_continued() {
    let unstored: [(&str, Spoil); 5] = [
        (
            "a `refusal` stop",
            Box::new(|message| message["stop_reason"] = json!("refusal")),
        ),
        (
            "a tool call cut by max_tokens",
            Box::new(|message| {
                message["stop_reason"] = json!("max_tokens");
                message["content"] =
                    json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]);
            }),
        ),
        (
            "a stop the relay does not know",
            Box::new(|message| message["stop_reason"] = json!("pause_turn")),
        ),
        (
            "no stop at all",
            Box::new(|message| message["stop_reason"] = Value::Null),
        ),
        (
            "a stream cut short",
            Box::new(|message| message["cut"] = json!(true)),
        ),
    ];
    for (what, spoil) in unstored {
        let spoil = Arc::new(spoil);
        for stream in [false, true] {
            if what == "a stream cut short" && !stream {
                continue;
            }
            let upstream = ThreadUpstream::new({
                let spoil = spoil.clone();
                move |_, call| {
                    let mut message = reply(call);
                    if call == 1 {
                        spoil(&mut message);
                    }
                    (200, message)
                }
            });
            let (app, _tmp) = threaded_app(upstream.clone());

            let _ = harness(&app, "conv", asking(conversation(1), stream)).await;
            // Whatever the client kept of that reply, the next turn starts over.
            let mut second = conversation(2);
            if what == "a tool call cut by max_tokens" {
                second[1]["content"] =
                    json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]);
                second[2]["content"] =
                    json!([{"type": "tool_result", "tool_use_id": "toolu_1", "content": "x"}]);
            }
            assert_eq!(harness(&app, "conv", asking(second, stream)).await.0, 200);

            assert_eq!(
                upstream.labels(),
                ["create", "create"],
                "{what}, stream={stream}"
            );
        }
    }
}

#[tokio::test]
async fn a_request_that_adds_no_user_message_after_the_reply_is_not_continued() {
    let after_reply = [
        // The reply alone: nothing new to send.
        json!([]),
        // An assistant message of the client's own after it.
        json!([{"role": "assistant", "content": "and another thing"}]),
    ];
    for extra in after_reply {
        let upstream = ThreadUpstream::answering();
        let (app, _tmp) = threaded_app(upstream.clone());
        let mut messages = vec![
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "pong"}),
        ];
        messages.extend(extra.as_array().cloned().unwrap_or_default());

        let _ = harness(&app, "conv", asking(conversation(1), false)).await;
        let _ = harness(&app, "conv", asking(Value::Array(messages), false)).await;

        assert_eq!(upstream.labels(), ["create", "create"]);
    }
}

#[tokio::test]
async fn a_message_that_only_looks_like_the_reply_is_not_skipped() {
    // A client that never kept the reply sends a user message with the same words where
    // the reply would stand. Continuing would drop it.
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());
    let second = json!([
        {"role": "user", "content": "turn 1"},
        {"role": "user", "content": "pong"},
        {"role": "user", "content": "turn 2"}
    ]);

    let _ = harness(&app, "conv", asking(conversation(1), false)).await;
    let _ = harness(&app, "conv", asking(second.clone(), false)).await;

    assert_eq!(upstream.labels(), ["create", "create"]);
    assert_eq!(upstream.calls()[1].body["messages"], second);
}

#[tokio::test]
async fn two_conversations_in_one_session_never_cross() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());
    let opening = |text: &str| json!([{"role": "user", "content": text}]);
    let grown = |text: &str| {
        json!([
            {"role": "user", "content": text},
            {"role": "assistant", "content": "pong"},
            {"role": "user", "content": format!("{text} again")}
        ])
    };

    for text in ["alpha", "beta"] {
        assert_eq!(
            harness(&app, "shared", asking(opening(text), false))
                .await
                .0,
            200
        );
    }
    // Each comes back and continues the reply to its own opening, not the other's.
    for text in ["alpha", "beta"] {
        assert_eq!(
            harness(&app, "shared", asking(grown(text), false)).await.0,
            200
        );
    }

    let calls = upstream.calls();
    assert_eq!(
        upstream.labels(),
        ["create", "create", "continue", "continue"]
    );
    assert_eq!(calls[2].threading, continuing("msg_1", 2));
    assert_eq!(calls[2].body["messages"], grown("alpha"));
    assert_eq!(calls[3].threading, continuing("msg_2", 2));
}

/// A harness asks a small model for a title in its conversation's session, between the
/// conversation's own turns. That request is not the conversation, and does not end its
/// thread.
#[tokio::test]
async fn a_side_request_in_the_same_session_does_not_end_the_thread() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());
    let side = json!({
        "model": "claude-haiku-4-5-20251001",
        "system": "Write a title.",
        "messages": [{"role": "user", "content": "turn 1"}]
    });

    assert_eq!(
        harness(&app, "conv", asking(conversation(1), true)).await.0,
        200
    );
    assert_eq!(harness(&app, "conv", side).await.0, 200);
    assert_eq!(
        harness(&app, "conv", asking(conversation(2), true)).await.0,
        200
    );

    assert_eq!(upstream.labels(), ["create", "create", "continue"]);
    assert_eq!(upstream.calls()[2].threading, continuing("msg_1", 2));
}

#[tokio::test]
async fn a_thread_does_not_follow_its_conversation_to_another_account() {
    let upstream = ThreadUpstream::answering();
    let tmp = tempfile::tempdir().expect("tempdir");
    pool_account(tmp.path(), "alice@example.com");
    pool_account(tmp.path(), "bob@example.com");
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    assert_eq!(
        harness(&app, "conv", asking(conversation(1), false))
            .await
            .0,
        200
    );
    let owner = upstream.calls()[0].account.token.email.clone();
    let (status, body) = toggle(
        app.clone(),
        "disable",
        json!({"account": owner}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        harness(&app, "conv", asking(conversation(2), false))
            .await
            .0,
        200
    );

    let calls = upstream.calls();
    assert_ne!(calls[1].account.token.email, owner);
    assert_eq!(upstream.labels(), ["create", "create"]);
    assert_eq!(calls[1].body["messages"], conversation(2));
}

/// A Claude Code client names its own beta set. A set that changed is a thread that cannot
/// go on: the vendor holds a thread to the set it opened with.
#[tokio::test]
async fn a_changed_beta_set_creates_instead_of_continuing() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());
    let cli = |betas: &'static str| {
        [
            ("user-agent", "claude-cli/2.1.322 (external, cli)"),
            ("anthropic-beta", betas),
        ]
    };
    let one = cli("first-beta-2026-01-01");
    let two = cli("first-beta-2026-01-01,second-beta-2026-01-02");

    for (turns, betas) in [(1, &one), (2, &one), (3, &two)] {
        let body = asking(conversation(turns), false);
        assert_eq!(harness_with(&app, Some("cli"), body, betas).await.0, 200);
    }

    assert_eq!(upstream.labels(), ["create", "continue", "create"]);
}

#[tokio::test]
async fn threads_off_sends_every_conversation_plain() {
    let upstream = ThreadUpstream::answering();
    let tmp = tempfile::tempdir().expect("tempdir");
    pool_account(tmp.path(), THE_ACCOUNT);
    let mut settings = config(tmp.path().to_path_buf());
    settings.cloaking.message_threads = false;
    let app = create_app_with_upstream(settings, upstream.clone());

    for turns in 1..=2 {
        assert_eq!(
            harness(&app, "conv", asking(conversation(turns), false))
                .await
                .0,
            200
        );
    }
    assert_eq!(upstream.labels(), ["plain", "plain"]);
}

#[tokio::test]
async fn a_request_translated_onto_anthropic_is_never_threaded() {
    let upstream = ThreadUpstream::answering();
    let (app, _tmp) = threaded_app(upstream.clone());

    let (status, _, body) = raw_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(upstream.labels(), ["plain"]);
}

#[tokio::test]
async fn messages_route_hands_new_conversations_to_the_configured_priority() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (email, access_token) in [
        ("alice@example.com", "anthropic-access-alice"),
        ("bob@example.com", "anthropic-access-bob"),
    ] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: access_token.to_string(),
                refresh_token: format!("{access_token}-refresh"),
                email: email.to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: email.to_string(),
                provider: ProviderId::anthropic(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
        )
        .expect("save token");
    }
    let upstream = Arc::new(FakeUpstream::default());
    // Bob carries a smaller Priority than the default 0, so every new conversation starts on him no
    // matter which prefix it carries (AC-2). The config is the only place the number comes
    // from: this is also the wiring check that `build_account_managers` hands it down.
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.priority.insert(
        "anthropic".to_string(),
        std::collections::BTreeMap::from([("bob@example.com".to_string(), -1)]),
    );
    let app = create_app_with_upstream(cfg, upstream.clone());

    // Two conversations, so two different cacheable prefixes. Neither alternates to the
    // default-Priority account: the order decides, not a rotation cursor (AC-6).
    for system in ["you are a poet", "you are a lawyer"] {
        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "system": system,
                        "messages": [{"role": "user", "content": "reply exactly: pong"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
    }

    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(
            call.account.token.access_token, "anthropic-access-bob",
            "a new conversation skipped the configured Priority"
        );
    }
}

#[tokio::test]
async fn one_conversation_stays_on_one_account() {
    // Each upstream account holds its own prompt cache, so alternating
    // accounts mid-conversation throws the prefix away on every turn. The
    // session the client already sends is what pins it.
    let tmp = tempfile::tempdir().expect("tempdir");
    for (email, access_token) in [
        ("alice@example.com", "anthropic-access-alice"),
        ("bob@example.com", "anthropic-access-bob"),
    ] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: access_token.to_string(),
                refresh_token: format!("{access_token}-refresh"),
                email: email.to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: email.to_string(),
                provider: ProviderId::anthropic(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
        )
        .expect("save token");
    }
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    for _ in 0..4 {
        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .header("x-claude-code-session-id", "conversation-a")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "messages": [{"role": "user", "content": "reply exactly: pong"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
    }

    let calls = upstream.calls();
    assert_eq!(calls.len(), 4);
    let served: std::collections::BTreeSet<&str> = calls
        .iter()
        .map(|call| call.account.token.access_token.as_str())
        .collect();
    assert_eq!(
        served.len(),
        1,
        "one conversation was split across {} accounts: {served:?}",
        served.len()
    );
}

#[tokio::test]
async fn without_a_configured_priority_new_conversations_do_not_alternate() {
    // AC-6. Equal Priority, no quota reading and no round-robin cursor left the order
    // fully determined by the Account key: both conversations start on alice, and a
    // Cooldown — not a turn count — is what moves the next one to bob.
    let tmp = tempfile::tempdir().expect("tempdir");
    for (email, access_token) in [
        ("alice@example.com", "anthropic-access-alice"),
        ("bob@example.com", "anthropic-access-bob"),
    ] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: access_token.to_string(),
                refresh_token: format!("{access_token}-refresh"),
                email: email.to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: email.to_string(),
                provider: ProviderId::anthropic(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
        )
        .expect("save token");
    }
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    for session in ["conversation-a", "conversation-b"] {
        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .header("x-claude-code-session-id", session)
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "messages": [{"role": "user", "content": "reply exactly: pong"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
    }

    let calls = upstream.calls();
    assert_eq!(
        calls[0].account.token.access_token, calls[1].account.token.access_token,
        "a rotation cursor still decides new conversations"
    );
    assert_eq!(
        calls[0].account.token.access_token,
        "anthropic-access-alice"
    );
}

/// A Messages request for `model` in the conversation the harness names `session`.
fn session_request(model: &str, session: &str) -> axum::http::Request<Body> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "reply exactly: pong"}]
    })
    .to_string();
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", body.len())
        .header("x-claude-code-session-id", session)
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn a_round_robin_pool_hands_out_new_conversations_in_turn_beside_a_priority_pool() {
    // round-robin-rotation AC-2, AC-3 and AC-7 through the routes: `rotation:` reaches the
    // Pool it names and no other. anthropic takes a turn per new conversation, and `a-1`'s
    // second turn stays on alice without taking one, so `a-3` lands on erin; codex keeps
    // its Priority order, where the Account key breaks the tie for every new conversation.
    let tmp = tempfile::tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com", "erin@example.com"] {
        save_provider_token(tmp.path(), ProviderId::anthropic(), email);
    }
    for email in ["carol@example.com", "dave@example.com"] {
        save_provider_token(tmp.path(), ProviderId::codex(), email);
    }
    let upstream = Arc::new(FakeUpstream::default());
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.rotation.insert(
        "anthropic".to_string(),
        pengepul::config::RotationMode::RoundRobin,
    );
    let app = create_app_with_upstream(cfg, upstream.clone());

    for (model, session) in [
        ("claude-sonnet-4-6", "a-1"),
        ("claude-sonnet-4-6", "a-2"),
        ("claude-sonnet-4-6", "a-1"),
        ("claude-sonnet-4-6", "a-3"),
        ("claude-sonnet-4-6", "a-4"),
        ("gpt-5.4", "c-1"),
        ("gpt-5.4", "c-2"),
        ("gpt-5.4", "c-3"),
    ] {
        let (status, body) = json_response(app.clone(), session_request(model, session)).await;
        assert_eq!(status, 200, "{session}: {body}");
    }

    let served: Vec<String> = upstream
        .calls()
        .iter()
        .map(|call| call.account.token.email.clone())
        .collect();
    assert_eq!(
        served,
        [
            "alice@example.com",
            "bob@example.com",
            "alice@example.com",
            "erin@example.com",
            "alice@example.com",
            "carol@example.com",
            "carol@example.com",
            "carol@example.com",
        ]
    );
}

#[tokio::test]
async fn admin_accounts_names_each_pools_rotation() {
    // round-robin-rotation AC-9: the payload says which Pools ignore the Priority their
    // records still carry, so no reader has to guess from the config.
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    save_provider_token(tmp.path(), ProviderId::codex(), "carol@example.com");
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.rotation.insert(
        "anthropic".to_string(),
        pengepul::config::RotationMode::RoundRobin,
    );
    let app = create_app_with_upstream(cfg, Arc::new(FakeUpstream::default()));

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["providers"]["anthropic"]["rotation"], "round-robin");
    assert_eq!(body["providers"]["codex"]["rotation"], "priority");
    assert_eq!(body["providers"]["grok"]["rotation"], "priority");
    // The records keep their Priority pair: the Pool's rotation is what says it is unread.
    assert_eq!(
        body["providers"]["anthropic"]["accounts"][0]["prioritySource"],
        "default"
    );
}

#[tokio::test]
async fn a_failover_in_a_round_robin_pool_takes_the_next_turn_and_keeps_it() {
    // round-robin-rotation AC-5 through the attempt loop: `s-1` draws alice, who answers
    // 429, and the retry is placed by the cursor on bob, where the conversation then stays.
    // The retry was a turn, so the next new conversation goes to erin; by Priority it would
    // have gone to bob as well.
    let tmp = tempfile::tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com", "erin@example.com"] {
        save_provider_token(tmp.path(), ProviderId::anthropic(), email);
    }
    let upstream = Arc::new(RetryUpstream::default());
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.rotation.insert(
        "anthropic".to_string(),
        pengepul::config::RotationMode::RoundRobin,
    );
    let app = create_app_with_upstream(cfg, upstream.clone());

    for session in ["s-1", "s-2", "s-1"] {
        let (status, body) =
            json_response(app.clone(), session_request("claude-sonnet-4-6", session)).await;
        assert_eq!(status, 200, "{session}: {body}");
    }

    let served: Vec<String> = upstream
        .calls()
        .iter()
        .map(|call| call.account.token.email.clone())
        .collect();
    assert_eq!(
        served,
        [
            "alice@example.com",
            "bob@example.com",
            "erin@example.com",
            "bob@example.com",
        ]
    );
}

#[tokio::test]
async fn admin_reload_applies_the_rotation_the_config_file_holds_now() {
    // round-robin-rotation AC-8. The relay re-reads the file it loaded: by Priority both new
    // conversations share alice; switched to round-robin, the turn starts after alice, the
    // Account Priority placed last; a mode the relay does not know refuses the reload and the
    // turn goes on; switched back, Priority decides again.
    let tmp = tempfile::tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com"] {
        save_provider_token(tmp.path(), ProviderId::anthropic(), email);
    }
    let config_path = tmp.path().join("config.yaml");
    let write = |rotation: &str| {
        std::fs::write(
            &config_path,
            format!(
                "auth-dir: {}\napi-keys: [sk-test]\nquota:\n  poll: false\n{rotation}",
                tmp.path().display()
            ),
        )
        .expect("write config");
    };
    write("");
    let config = pengepul::config::load_config(Some(&config_path), Some(tmp.path()), tmp.path())
        .expect("load config");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config, upstream.clone());
    let reload = || async {
        json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/admin/reload")
                .header("authorization", "Bearer sk-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    };
    let converse = |sessions: &'static [&'static str]| {
        let app = app.clone();
        async move {
            for session in sessions {
                let (status, body) =
                    json_response(app.clone(), session_request("claude-sonnet-4-6", session)).await;
                assert_eq!(status, 200, "{session}: {body}");
            }
        }
    };

    converse(&["r-1", "r-2"]).await;
    write("rotation:\n  anthropic: round-robin\n");
    assert_eq!(reload().await.0, 200);
    converse(&["r-3", "r-4"]).await;

    write("rotation:\n  anthropic: sideways\n");
    let (status, body) = reload().await;
    assert_eq!(status, 500, "{body}");
    assert!(
        !body.to_string().contains("sideways"),
        "the response quotes the file: {body}"
    );
    converse(&["r-5"]).await;

    write("");
    assert_eq!(reload().await.0, 200);
    converse(&["r-6", "r-7"]).await;

    let served: Vec<String> = upstream
        .calls()
        .iter()
        .map(|call| call.account.token.email.clone())
        .collect();
    assert_eq!(
        served,
        [
            "alice@example.com",
            "alice@example.com",
            "bob@example.com",
            "alice@example.com",
            "bob@example.com",
            "alice@example.com",
            "alice@example.com",
        ]
    );
}

#[tokio::test]
async fn a_reload_refused_after_its_file_loads_applies_no_rotation_either() {
    // A file can load and still refuse the reload: here it drops a configured Provider that
    // serves until a restart. The rotation in that same file must not apply, so the turn goes
    // on to erin; had the reload switched anthropic to priority, r-3 would land on alice.
    let tmp = tempfile::tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com", "erin@example.com"] {
        save_provider_token(tmp.path(), ProviderId::anthropic(), email);
    }
    let config_path = tmp.path().join("config.yaml");
    let write = |rest: &str| {
        std::fs::write(
            &config_path,
            format!(
                "auth-dir: {}\napi-keys: [sk-test]\nquota:\n  poll: false\n{rest}",
                tmp.path().display()
            ),
        )
        .expect("write config");
    };
    write(
        "providers:\n  groq:\n    base-url: https://api.groq.com/openai/v1\nrotation:\n  anthropic: round-robin\n",
    );
    let config = pengepul::config::load_config(Some(&config_path), Some(tmp.path()), tmp.path())
        .expect("load config");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config, upstream.clone());
    for session in ["r-1", "r-2"] {
        let (status, body) =
            json_response(app.clone(), session_request("claude-sonnet-4-6", session)).await;
        assert_eq!(status, 200, "{session}: {body}");
    }

    write("rotation:\n  anthropic: priority\n");
    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 500, "{body}");
    let (status, body) =
        json_response(app.clone(), session_request("claude-sonnet-4-6", "r-3")).await;
    assert_eq!(status, 200, "r-3: {body}");

    let served: Vec<String> = upstream
        .calls()
        .iter()
        .map(|call| call.account.token.email.clone())
        .collect();
    assert_eq!(
        served,
        ["alice@example.com", "bob@example.com", "erin@example.com"]
    );
}

#[tokio::test]
async fn messages_route_retries_next_account_after_retryable_upstream_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (email, access_token) in [
        ("alice@example.com", "anthropic-access-alice"),
        ("bob@example.com", "anthropic-access-bob"),
    ] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: access_token.to_string(),
                refresh_token: format!("{access_token}-refresh"),
                email: email.to_string(),
                expires_at: "2030-01-01T00:00:00Z".to_string(),
                account_uuid: email.to_string(),
                provider: ProviderId::anthropic(),
                id_token: None,
                last_refresh_at: None,
                plan_type: None,
                project_id: None,
            },
        )
        .expect("save token");
    }
    let upstream = Arc::new(RetryUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["content"][0]["text"], "pong");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls
            .iter()
            .map(|call| call.account.token.access_token.as_str())
            .collect::<Vec<_>>(),
        ["anthropic-access-alice", "anthropic-access-bob"]
    );
}

/// Answer every Messages request with the same rejection, keeping the accounts it was
/// asked for.
#[derive(Default)]
struct RateLimitedUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl RateLimitedUpstream {
    fn calls(&self) -> Vec<UpstreamRequest> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl UpstreamClient for RateLimitedUpstream {
    fn anthropic_messages(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                // A rejected response still carries the unified headers in
                // reality, and they are the reading an operator wants at
                // exactly that moment.
                quota: Some(QuotaSnapshot {
                    source: "headers".to_string(),
                    observed_at: "2026-10-28T09:47:39Z".to_string(),
                    representative: Some("seven_day".to_string()),
                    windows: std::collections::BTreeMap::from([
                        (
                            "5h".to_string(),
                            QuotaWindow {
                                used_pct: 100.0,
                                resets_at: Some(1_793_188_800),
                                status: Some("rejected".to_string()),
                            },
                        ),
                        (
                            "week".to_string(),
                            QuotaWindow {
                                used_pct: 91.0,
                                resets_at: Some(1_793_293_200),
                                status: Some("allowed_warning".to_string()),
                            },
                        ),
                    ]),
                }),
                retry_hint: None,
                status: axum::http::StatusCode::TOO_MANY_REQUESTS,
                body: json!({"error": {"message": "rate limited"}}),
            })
        })
    }

    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("not exercised")
    }
    fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("not exercised")
    }
    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("not exercised")
    }
    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        unreachable!("not exercised")
    }
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        unreachable!("not exercised")
    }
}

/// ADR-0027, at the surface the client sees. A Pool that holds one account has no
/// sibling for a Cooldown to hand the next request to, so the vendor's rejection is
/// answered as-is. Before this, one 429 parked the only account — a second at the base,
/// doubling per consecutive failure — and the next request was refused with a 503
/// `no_account_for_provider` before it left the process: a local error the client could
/// do nothing with, in place of the one it could act on.
#[tokio::test]
async fn a_lone_account_is_never_parked_out_of_rotation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access-solo".to_string(),
            refresh_token: "anthropic-refresh-solo".to_string(),
            email: "solo@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "solo@example.com".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(RateLimitedUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    for attempt in 1..=2 {
        let (status, body) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "messages": [{"role": "user", "content": "reply exactly: pong"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;

        assert_eq!(status, 429, "request {attempt} did not reach the upstream");
        assert_eq!(body["error"]["message"], "rate limited");
    }

    // The 429's own rate-limit headers are booked against the account, and the
    // admin payload is where a widget reads them.
    let (_, accounts) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let entry = &accounts["providers"]["anthropic"]["accounts"][0];
    assert_eq!(entry["email"], "solo@example.com");
    assert_eq!(entry["quota"]["source"], "headers");
    assert_eq!(entry["quota"]["windows"]["5h"]["usedPct"], 100.0);
    assert_eq!(entry["quota"]["windows"]["5h"]["status"], "rejected");
    assert_eq!(entry["quota"]["windows"]["week"]["usedPct"], 91.0);
    assert_eq!(entry["quota"]["representative"], "seven_day");

    let calls = upstream.calls();
    assert_eq!(
        calls.len(),
        2,
        "the relay answered its own 503 instead of asking the lone account again"
    );
    assert!(
        calls
            .iter()
            .all(|call| call.account.token.email == "solo@example.com")
    );
}

#[tokio::test]
async fn chat_completions_route_adapts_anthropic_response_to_openai() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    assert_eq!(body["usage"]["prompt_tokens"], 1);
}

#[tokio::test]
async fn chat_completions_route_streams_anthropic_response_to_openai() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, headers, body) = raw_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(body.contains("\"object\":\"chat.completion.chunk\""));
    assert!(body.contains("\"content\":\"pong\""));
    assert!(body.contains("data: [DONE]"));

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let account = &body["providers"]["anthropic"]["accounts"][0];
    assert_eq!(account["totalSuccesses"], 1);
    assert_eq!(account["totalInputTokens"], 1);
    assert_eq!(account["totalOutputTokens"], 1);
}

#[tokio::test]
async fn responses_route_adapts_anthropic_response_to_responses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"model": "claude-sonnet-4-6", "input": "reply exactly: pong"}).to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["object"], "response");
    assert_eq!(body["output_text"], "pong");
}

#[tokio::test]
async fn responses_route_sends_web_search_and_reasoning_to_anthropic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "input": "latest docs?",
                    "tools": [{"type": "web_search"}],
                    "reasoning": {"effort": "low"}
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["object"], "response");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["tools"],
        json!([{"type": "web_search_20250305", "name": "web_search"}])
    );
    assert_eq!(calls[0].body["thinking"]["budget_tokens"], 4096);
}

#[tokio::test]
async fn count_tokens_route_forwards_anthropic_account_with_resolved_model() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["input_tokens"], 2);
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["model"], "claude-sonnet-4-6");
}

#[tokio::test]
async fn messages_route_translates_anthropic_payload_for_codex() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "messages": [{"role": "user", "content": "latest docs?"}],
                    "tools": [{
                        "type": "web_search_20250305",
                        "name": "web_search",
                        "allowed_domains": ["docs.anthropic.com"]
                    }]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["text"], "ok");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["tools"],
        json!([{"type": "web_search", "filters": {"allowed_domains": ["docs.anthropic.com"]}}])
    );
    assert_eq!(calls[0].body["stream"], true);
    assert_eq!(calls[0].account.token.access_token, "codex-access");
}

#[tokio::test]
async fn messages_route_forwards_anthropic_tool_choice_for_codex() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "messages": [{"role": "user", "content": "weather?"}],
                    "tools": [{
                        "name": "get_weather",
                        "description": "Get weather",
                        "input_schema": {
                            "type": "object",
                            "properties": {"city": {"type": "string"}}
                        }
                    }],
                    "tool_choice": {"type": "tool", "name": "get_weather"}
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["tool_choice"],
        json!({"type": "function", "name": "get_weather"})
    );
    assert_eq!(calls[0].body["stream"], true);
}

#[tokio::test]
async fn codex_chat_falls_back_to_stable_cache_keys_only_for_unnamed_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.com");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let mut body = json!({
        "model": "codex/gpt-5.4",
        "messages": [{"role":"system","content":"fixture"},{"role":"user","content":"first"}],
        "tools": [{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
    });
    for turn in 0..5 {
        let mut req = axum::http::Request::post("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json");
        match turn {
            1 => {
                body["stream"] = json!(true);
                body["messages"].as_array_mut().unwrap().extend([
                    json!({"role":"assistant","content":"ok"}),
                    json!({"role":"user","content":"continue"}),
                ]);
            }
            2 => body["messages"][1]["content"] = json!("different"),
            3 => req = req.header("x-session-id", "client-session"),
            4 => body["prompt_cache_key"] = json!("client-key"),
            _ => {}
        }
        let data = body.to_string();
        let request = req
            .header("content-length", data.len())
            .body(Body::from(data))
            .unwrap();
        assert_eq!(raw_response(app.clone(), request).await.0, 200);
    }
    let calls = upstream.calls.lock().unwrap();
    let keys: Vec<_> = calls
        .iter()
        .map(|r| r.body["prompt_cache_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys[0].len(), 64);
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
    assert_eq!(keys[3], "client-session");
    assert_eq!(keys[4], "client-key");
}

#[tokio::test]
async fn chat_completions_route_adapts_codex_response_to_openai() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "messages": [{"role": "user", "content": "reply exactly: ok"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    assert_eq!(body["usage"]["total_tokens"], 2);
}

#[tokio::test]
async fn chat_completions_route_streams_codex_usage_to_account_stats() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, headers, body) = raw_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: ok"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(body.contains("\"content\":\"ok\""));
    assert!(body.contains("data: [DONE]"));

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let account = &body["providers"]["codex"]["accounts"][0];
    assert_eq!(account["quota"]["windows"]["5h"]["usedPct"], 42.0);
    assert_eq!(account["totalSuccesses"], 1);
    assert_eq!(account["totalInputTokens"], 1);
    assert_eq!(account["totalOutputTokens"], 1);
}

#[tokio::test]
async fn chat_completions_route_records_generic_stream_usage() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, _headers, body) = raw_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("data: [DONE]"));

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let account = &body["providers"]["groq"]["accounts"][0];
    assert_eq!(account["totalSuccesses"], 1);
    // The fake upstream's final chunk carries usage before [DONE]; the
    // relay must read it the way it reads the non-streamed body.
    //
    // 17, not 21: an OpenAI-dialect `prompt_tokens` is the whole prompt and
    // `cached_tokens` sits inside it, so a cache read is not input (ADR-0023,
    // docs/specs/cache-counter-semantics.md AC-2).
    assert_eq!(account["totalInputTokens"], 17);
    assert_eq!(account["totalOutputTokens"], 22);
    assert_eq!(account["totalCacheReadInputTokens"], 4);
}

/// An upstream whose `usage` is whatever the test chose, served on both JSON routes this
/// relay records from. It exists so one set of numbers can be sent through two Providers
/// and the recorded counters compared: the cache counts sit *beside* `input_tokens` on
/// the Anthropic wire and *inside* the prompt count on the `OpenAI` one, and that placement
/// is the only thing under test.
struct ChosenUsageUpstream {
    usage: Value,
}

impl UpstreamClient for ChosenUsageUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let usage = self.usage.clone();
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "chatcmpl_usage",
                    "object": "chat.completion",
                    "model": "llama-3.3-70b",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "pong"},
                        "finish_reason": "stop"
                    }],
                    "usage": usage
                }),
            })
        })
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("the usage tests do not stream")
    }

    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let usage = self.usage.clone();
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "pong"}],
                    "stop_reason": "end_turn",
                    "usage": usage
                }),
            })
        })
    }

    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("the usage tests do not stream")
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("the usage tests do not count tokens")
    }

    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let usage = self.usage.clone();
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "resp_1",
                    "object": "response",
                    "status": "completed",
                    "model": "gpt-5.4",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "pong", "annotations": []}]
                    }],
                    "usage": usage
                }),
            })
        })
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("the usage tests do not stream")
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

/// One account, saved where the relay loads its pool from.
fn save_provider_token(dir: &std::path::Path, provider: ProviderId, email: &str) {
    save_token(
        dir,
        &TokenData {
            access_token: format!("access-{email}"),
            refresh_token: format!("refresh-{email}"),
            email: email.to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: format!("acct-{email}"),
            provider,
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
}

/// What `status` and `usage` call carried load: every token the upstream processed,
/// counted once. It is the number this whole change exists to make dialect-independent,
/// so it is asserted from the counters rather than recomputed in the view.
fn carried_load(account: &Value) -> i64 {
    [
        "totalInputTokens",
        "totalOutputTokens",
        "totalCacheReadInputTokens",
        "totalCacheCreationInputTokens",
    ]
    .iter()
    .map(|field| account[*field].as_i64().unwrap_or(0))
    .sum()
}

/// The counters of the pool's one account, as `/admin/accounts` reports them.
async fn recorded_usage(app: axum::Router, pool: &str) -> Value {
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    body["providers"][pool]["accounts"][0].clone()
}

#[tokio::test]
async fn an_anthropic_usage_keeps_its_input_beside_its_cache_counts() {
    // Anthropic's `input_tokens` is already the uncached tail — the tokens after the last
    // cache breakpoint — so the two cache counters beside it must not be subtracted a
    // second time. The numbers are the same shape as the Codex test below and the answer
    // is the opposite one, because the dialect decides and not the field name (AC-3).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "anthropic@example.com");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "cache_read_input_tokens": 2,
            "cache_creation_input_tokens": 1
        }),
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "anthropic").await;
    assert_eq!(
        account["totalInputTokens"], 100,
        "an Anthropic input count was treated as though it held the cache"
    );
    assert_eq!(account["totalCacheReadInputTokens"], 2);
    assert_eq!(account["totalCacheCreationInputTokens"], 1);
    // 100 + 5 + 2 + 1: this 103-token prompt is counted once. The OpenAI-dialect
    // sibling describes the same prompt as `input_tokens: 103` with the cache inside
    // it and must land on the same total (AC-8).
    assert_eq!(carried_load(&account), 108);
}

#[tokio::test]
async fn a_codex_usage_records_only_the_uncached_input() {
    // The Responses wire reports `input_tokens` as the whole input, with
    // `input_tokens_details.cached_tokens` a slice of it: 40 of these 100 tokens were
    // served from cache and 60 were not (AC-1, and AC-2 on the Responses shape).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.com");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "total_tokens": 105,
            "input_tokens_details": {"cached_tokens": 40}
        }),
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "input": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "codex").await;
    assert_eq!(account["totalInputTokens"], 60);
    assert_eq!(account["totalCacheReadInputTokens"], 40);
}

#[tokio::test]
async fn more_cached_tokens_than_input_records_no_negative_input() {
    // An upstream that reports more cached tokens than prompt tokens is broken, and a
    // token counter is the wrong place to notice. What it must not do is record a
    // negative input for every later total to inherit (AC-7).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.com");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "input_tokens": 10,
            "output_tokens": 1,
            "total_tokens": 11,
            "input_tokens_details": {"cached_tokens": 5000}
        }),
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "input": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "codex").await;
    assert_eq!(account["totalInputTokens"], 0);
    assert_eq!(account["totalCacheReadInputTokens"], 5000);
}

#[tokio::test]
async fn a_codex_cache_write_is_recorded_as_a_cache_write() {
    // GPT-5.6 writes cache and reports it *inside* the input count, at
    // `input_tokens_details.cache_write_tokens`. Recording it is what makes the two input
    // categories the vendor bills separately — cached and written — visible at all, and
    // subtracting it beside the cache read is what keeps these 103 prompt tokens counted
    // once (AC-6, AC-8). Its sibling on the other wire is
    // `an_anthropic_usage_keeps_its_input_beside_its_cache_counts`, which describes the
    // same 103-token prompt and must reach the same 108.
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.com");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "input_tokens": 103,
            "output_tokens": 5,
            "total_tokens": 108,
            "input_tokens_details": {"cached_tokens": 2, "cache_write_tokens": 1}
        }),
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "input": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "codex").await;
    assert_eq!(
        account["totalInputTokens"], 100,
        "the cache write was left inside the input count"
    );
    assert_eq!(account["totalCacheReadInputTokens"], 2);
    assert_eq!(
        account["totalCacheCreationInputTokens"], 1,
        "a Responses cache write was not recorded at all"
    );
    assert_eq!(carried_load(&account), 108);
}

#[tokio::test]
async fn a_chat_cache_write_is_recorded_as_a_cache_write() {
    // OpenRouter publishes `cache_write_tokens` in the *chat* shape, beside `cached_tokens`
    // in the same `prompt_tokens_details` object, so a chat-only reader loses it.
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "prompt_tokens": 103,
            "completion_tokens": 5,
            "total_tokens": 108,
            "prompt_tokens_details": {"cached_tokens": 2, "cache_write_tokens": 1}
        }),
    });
    let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "groq").await;
    assert_eq!(account["totalInputTokens"], 100);
    assert_eq!(account["totalCacheReadInputTokens"], 2);
    assert_eq!(
        account["totalCacheCreationInputTokens"], 1,
        "a chat cache write was not recorded at all"
    );
    assert_eq!(carried_load(&account), 108);
}

#[tokio::test]
async fn a_flat_cached_tokens_is_read_beside_the_nested_one() {
    // Moonshot/Kimi define `cached_tokens` as a sibling of `prompt_tokens` — there is no
    // `prompt_tokens_details` in that schema at all — so a nested-only reader records 0
    // cache reads for every Kimi request (AC-4).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "prompt_tokens": 21,
            "completion_tokens": 5,
            "total_tokens": 26,
            "cached_tokens": 4
        }),
    });
    let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "groq").await;
    assert_eq!(
        account["totalCacheReadInputTokens"], 4,
        "a flat cached_tokens was not read"
    );
    assert_eq!(account["totalInputTokens"], 17);
}

#[tokio::test]
async fn a_deepseek_cache_hit_becomes_the_cache_read_and_the_miss_the_input() {
    // DeepSeek publishes no `cached_tokens` at all: it splits the input into
    // `prompt_cache_hit_tokens` and `prompt_cache_miss_tokens`. Reading the hit as a cache
    // read leaves the miss as the input, which is the same number DeepSeek reports for it
    // — the split is complementary, so `prompt_tokens - hit = miss` (AC-5).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "total_tokens": 105,
            "prompt_cache_hit_tokens": 90,
            "prompt_cache_miss_tokens": 10
        }),
    });
    let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "groq").await;
    assert_eq!(
        account["totalCacheReadInputTokens"], 90,
        "a DeepSeek cache hit was recorded as 0"
    );
    assert_eq!(
        account["totalInputTokens"], 10,
        "the uncached input is the miss count, and 10 is what DeepSeek calls it"
    );
}

#[tokio::test]
async fn output_tokens_include_reasoning_where_the_vendor_counts_it_outside() {
    // `output_tokens` means every token the model generated, so `carried load` is the
    // `total_tokens` the vendor billed. xAI's chat dialect counts reasoning *outside*
    // `completion_tokens` and inside `total_tokens` (its own example: 32 + 9 + 110 = 151),
    // so 9 must become 119 or carried load reads 41 against a billed 151. OpenAI counts
    // reasoning *inside* `completion_tokens`, so folding there would make carried 135
    // against a billed 120 (AC-10).
    let cases = [
        (
            "xai chat",
            json!({
                "prompt_tokens": 32,
                "completion_tokens": 9,
                "total_tokens": 151,
                "prompt_tokens_details": {"cached_tokens": 8},
                "completion_tokens_details": {"reasoning_tokens": 110}
            }),
            119,
            110,
            151,
        ),
        (
            "openai",
            json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "completion_tokens_details": {"reasoning_tokens": 15}
            }),
            20,
            15,
            120,
        ),
    ];
    for (label, usage, output, reasoning, billed) in cases {
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &groq_key_token()).expect("save groq key");
        let upstream = Arc::new(ChosenUsageUpstream { usage });
        let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .body(Body::from(
                    json!({
                        "model": "groq/llama-3.3-70b",
                        "messages": [{"role": "user", "content": "reply exactly: pong"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200, "[{label}]");

        let account = recorded_usage(app, "groq").await;
        assert_eq!(account["totalOutputTokens"], output, "[{label}] out");
        assert_eq!(
            account["totalReasoningOutputTokens"], reasoning,
            "[{label}] reasoning"
        );
        assert_eq!(
            carried_load(&account),
            billed,
            "[{label}] carried load is not the total the vendor billed"
        );
    }
}

#[tokio::test]
async fn an_anthropic_iterations_array_is_not_summed_into_the_counters() {
    // Anthropic's usage also carries `iterations[]`, each entry repeating the whole set of
    // counters for one internal pass. Nothing reads it, and that is the correct behaviour:
    // summing it would multiply every count by the number of passes. The numbers here are
    // the ones `an_anthropic_usage_keeps_its_input_beside_its_cache_counts` uses, so the
    // two tests disagree the moment a reader starts walking the array (AC-9).
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "anthropic@example.com");
    let pass = |kind: &str| {
        json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "cache_read_input_tokens": 2,
            "cache_creation_input_tokens": 1,
            "type": kind
        })
    };
    let upstream = Arc::new(ChosenUsageUpstream {
        usage: json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "cache_read_input_tokens": 2,
            "cache_creation_input_tokens": 1,
            "iterations": [pass("message"), pass("compaction")]
        }),
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let account = recorded_usage(app, "anthropic").await;
    assert_eq!(
        account["totalInputTokens"], 100,
        "the iterations array was summed into the input count"
    );
    assert_eq!(account["totalOutputTokens"], 5);
    assert_eq!(account["totalCacheReadInputTokens"], 2);
    assert_eq!(account["totalCacheCreationInputTokens"], 1);
}

#[tokio::test]
async fn chat_route_preserves_responses_web_search_for_codex() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "messages": [{"role": "user", "content": "latest docs?"}],
                    "responses_tools": [{"type": "web_search", "search_context_size": "low"}],
                    "responses_tool_choice": "auto"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["tools"],
        json!([{"type": "web_search", "search_context_size": "low"}])
    );
    assert_eq!(calls[0].body["tool_choice"], "auto");
    assert_eq!(calls[0].body["stream"], true);
}

#[tokio::test]
async fn responses_route_normalizes_string_input_for_codex() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "codex-access".to_string(),
            refresh_token: "codex-refresh".to_string(),
            email: "codex@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-codex".to_string(),
            provider: ProviderId::codex(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "gpt-5.4",
                    "input": "reply exactly: ok",
                    "max_output_tokens": 32
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["input"],
        json!([{"role": "user", "content": "reply exactly: ok"}])
    );
}

#[tokio::test]
async fn admin_accounts_lists_configured_provider_keys_loaded_at_startup() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Save a static key the way `pengepul login --provider groq --key` would.
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "gsk-secret".to_string(),
            refresh_token: String::new(),
            email: "key-12345678".to_string(),
            expires_at: String::new(),
            account_uuid: "acct".to_string(),
            provider: ProviderId::generic("groq"),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save groq key");

    let mut cfg = config(tmp.path().to_path_buf());
    cfg.providers.insert(
        "groq".to_string(),
        pengepul::config::ConfiguredProvider {
            base_url: "https://api.groq.com/openai/v1".to_string(),
            models: std::collections::BTreeMap::new(),
        },
    );
    let app = create_app(cfg);

    let (status, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(accounts["providers"]["groq"]["account_count"], 1);
    assert_eq!(
        accounts["providers"]["groq"]["accounts"][0]["email"],
        "key-12345678"
    );
    assert_eq!(
        accounts["providers"]["groq"]["accounts"][0]["available"],
        true
    );
}

#[derive(Default)]
struct GenericUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl GenericUpstream {
    fn calls(&self) -> Vec<UpstreamRequest> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl UpstreamClient for GenericUpstream {
    fn generic_chat(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "chatcmpl_generic",
                    "object": "chat.completion",
                    "model": "llama-3.3-70b",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }),
            })
        })
    }

    fn generic_chat_stream(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":21,\"completion_tokens\":22,\"prompt_tokens_details\":{\"cached_tokens\":4},\"completion_tokens_details\":{\"reasoning_tokens\":7}}}\n\n",
                    )),
                    Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                ])),
            })
        })
    }

    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used in generic tests")
    }

    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used in generic tests")
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in generic tests")
    }

    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used in generic tests")
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in generic tests")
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

fn static_key_token(provider: &str, label: &str) -> TokenData {
    TokenData {
        access_token: format!("secret-{provider}-{label}"),
        refresh_token: String::new(),
        email: label.to_string(),
        expires_at: String::new(),
        account_uuid: format!("acct-{label}"),
        provider: ProviderId::generic(provider),
        id_token: None,
        last_refresh_at: None,
        plan_type: None,
        project_id: None,
    }
}

fn groq_key_token() -> TokenData {
    TokenData {
        access_token: "gsk-secret".to_string(),
        refresh_token: String::new(),
        email: "key-12345678".to_string(),
        expires_at: String::new(),
        account_uuid: "acct-groq".to_string(),
        provider: ProviderId::generic("groq"),
        id_token: None,
        last_refresh_at: None,
        plan_type: None,
        project_id: None,
    }
}

fn config_with_groq(auth_dir: PathBuf) -> Config {
    let mut cfg = config(auth_dir);
    cfg.providers.insert(
        "groq".to_string(),
        pengepul::config::ConfiguredProvider {
            base_url: "https://api.groq.com/openai/v1".to_string(),
            models: std::collections::BTreeMap::new(),
        },
    );
    cfg
}

fn config_with_static_provider(name: &str, auth_dir: PathBuf) -> Config {
    let mut cfg = config(auth_dir);
    cfg.providers.insert(
        name.to_string(),
        pengepul::config::ConfiguredProvider {
            base_url: format!("https://{name}.example/v1"),
            models: std::collections::BTreeMap::new(),
        },
    );
    cfg
}

#[tokio::test]
async fn chat_completions_with_a_configured_model_reaches_the_endpoint_with_a_bare_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["model"], "llama-3.3-70b");
    assert_eq!(calls[0].account.token.access_token, "gsk-secret");
    assert_eq!(calls[0].account.provider.id.as_ref(), "groq");
}

#[tokio::test]
async fn a_model_prefix_no_configured_provider_claims_is_unknown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "mistral/mistral-large",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown model")
    );
    assert!(upstream.calls().is_empty());
}

#[tokio::test]
async fn a_messages_request_reaches_a_generic_endpoint_as_chat_completions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "max_tokens": 16,
                    "system": "be brief",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    // What went up is the endpoint's own dialect: a system message rather
    // than a `system` field, and the bare model id.
    let sent = upstream.calls().first().cloned().expect("one call");
    assert_eq!(sent.body["model"], "llama-3.3-70b");
    assert!(sent.body.get("system").is_none(), "{}", sent.body);
    assert_eq!(sent.body["messages"][0]["role"], "system");
    assert_eq!(sent.body["messages"][0]["content"], "be brief");
    assert_eq!(sent.body["messages"][1]["role"], "user");
    assert_eq!(sent.body["max_tokens"], 16);
    // And what came back is Messages again, which is what the client reads.
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["stop_reason"], "end_turn");
}

#[tokio::test]
async fn generic_models_answer_501_on_responses_and_count_tokens() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    // Messages is served now, by translation onto Chat Completions. These
    // two are not: Responses has no client asking for it, and count_tokens
    // is anthropic's own endpoint.
    for (uri, body) in [
        (
            "/v1/responses",
            json!({"model": "groq/llama-3.3-70b", "input": "hi"}),
        ),
        (
            "/v1/messages/count_tokens",
            json!({
                "model": "groq/llama-3.3-70b",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        ),
    ] {
        let (status, body) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1024")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;

        assert_eq!(status, 501, "{uri} answered");
        assert_eq!(body["error"]["type"], "unsupported_endpoint_for_provider");
    }
    assert!(upstream.calls().is_empty());
}

struct FirstKeyFailsUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl UpstreamClient for FirstKeyFailsUpstream {
    fn generic_chat(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let fail = request.account.token.access_token == "gsk-secret";
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: if fail {
                    axum::http::StatusCode::TOO_MANY_REQUESTS
                } else {
                    axum::http::StatusCode::OK
                },
                body: if fail {
                    json!({"error": {"message": "rate limited"}})
                } else {
                    json!({
                        "id": "chatcmpl_ok",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
                    })
                },
            })
        })
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("stream not used in generic failover test")
    }

    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used")
    }

    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used")
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used")
    }

    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used")
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used")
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

#[tokio::test]
async fn generic_failover_moves_between_keys_of_the_same_endpoint_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save first key");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "gsk-second".to_string(),
            refresh_token: String::new(),
            email: "key-87654321".to_string(),
            expires_at: String::new(),
            account_uuid: "acct-groq-2".to_string(),
            provider: ProviderId::generic("groq"),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save second key");

    let upstream = Arc::new(FirstKeyFailsUpstream {
        calls: Mutex::new(Vec::new()),
    });
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    let calls = upstream.calls.lock().expect("calls lock");
    let keys: Vec<_> = calls
        .iter()
        .map(|c| c.account.token.access_token.clone())
        .collect();
    assert_eq!(keys, ["gsk-secret", "gsk-second"]);
    assert!(
        calls
            .iter()
            .all(|c| c.account.provider.id.as_ref() == "groq")
    );
}

#[derive(Default)]
struct ModelsUpstream {
    calls: Mutex<Vec<ProviderKind>>,
}

impl UpstreamClient for ModelsUpstream {
    fn fetch_models(
        &self,
        kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        self.calls.lock().expect("calls lock").push(kind);
        let ids = if kind == ProviderKind::Generic {
            vec!["llama-3.3-70b-versatile".to_string()]
        } else {
            Vec::new()
        };
        let mut metadata = BTreeMap::new();
        if kind == ProviderKind::Generic {
            metadata.insert(
                "llama-3.3-70b-versatile".to_string(),
                ModelMetadata {
                    context_window: Some(131_072),
                    max_output_tokens: Some(32_768),
                    input_modalities: Some(vec!["text".to_string()]),
                    reasoning: None,
                    pricing: Some(ModelPricing {
                        input_per_million: Some(0.59),
                        output_per_million: Some(0.79),
                        cache_read_per_million: None,
                        cache_write_per_million: None,
                    }),
                },
            );
        }
        Box::pin(async move { Ok(FetchedModels::with_metadata(ids, metadata)) })
    }
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("chat not used in models test")
    }
    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("stream not used in models test")
    }
    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used in models test")
    }
    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used in models test")
    }
    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in models test")
    }
    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used in models test")
    }
    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in models test")
    }
}

#[tokio::test]
async fn v1_models_advertises_fetched_configured_models_with_their_prefix() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(ModelsUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());

    // The catalog refresh loop runs on a spawned task right after app creation;
    // poll the route until the fetch lands (bounded, then fail).
    let mut ids = Vec::new();
    for _ in 0..50 {
        let (status, body) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .uri("/v1/models")
                .header("authorization", "Bearer sk-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        ids = body["data"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["id"].as_str().map(ToOwned::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if ids.iter().any(|id| id == "groq/llama-3.3-70b-versatile") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    assert!(
        ids.iter().any(|id| id == "groq/llama-3.3-70b-versatile"),
        "advertised ids: {ids:?}"
    );
}

#[derive(Default)]
struct BillingFailoverUpstream {
    /// account labels that have been called, in order
    calls: Mutex<Vec<String>>,
}

impl UpstreamClient for BillingFailoverUpstream {
    fn generic_chat(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let email = request.account.token.email.clone();
        let mut calls = self.calls.lock().expect("calls lock");
        let call_index = calls.len() + 1;
        calls.push(email);
        drop(calls);
        Box::pin(async move {
            if call_index == 1 {
                Ok(UpstreamJsonResponse {
                    quota: None,
                    retry_hint: None,
                    status: axum::http::StatusCode::BAD_REQUEST,
                    body: json!({
                        "error": {
                            "message": "You have insufficient credits to make this request. Please purchase more credits to continue using the service.",
                            "type": "invalid_request_error",
                            "code": "BAD_REQUEST"
                        }
                    }),
                })
            } else {
                Ok(UpstreamJsonResponse {
                    quota: None,
                    retry_hint: None,
                    status: axum::http::StatusCode::OK,
                    body: json!({
                        "id": "chatcmpl_billfailover",
                        "object": "chat.completion",
                        "model": "gpt-5.6-sol",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                    }),
                })
            }
        })
    }
    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("stream not used in billing failover test")
    }
    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used in billing failover test")
    }
    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used in billing failover test")
    }
    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in billing failover test")
    }
    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used in billing failover test")
    }
    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in billing failover test")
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

#[tokio::test]
async fn billing_scoped_upstream_rejection_fails_over_to_the_next_account() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90"))
        .expect("save first key");
    save_token(tmp.path(), &static_key_token("commandcode", "key-d792179a"))
        .expect("save second key");
    let upstream = Arc::new(BillingFailoverUpstream::default());
    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        upstream.clone(),
    );

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1024")
            .body(Body::from(
                json!({
                    "model": "commandcode/gpt-5.6-sol",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    // The first account is out of credits; the request still succeeds on the sibling.
    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    let calls = upstream.calls.lock().expect("calls lock").clone();
    assert_eq!(
        calls.len(),
        2,
        "failover should have reached the second account"
    );
    assert_ne!(
        calls[0], calls[1],
        "failover must move to a different account"
    );
    // the drained account is marked billing, so rotation skips it for a long while
    let (admin_status, admin) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(admin_status, 200);
    let drained = admin["providers"]["commandcode"]["accounts"]
        .as_array()
        .and_then(|accounts| accounts.iter().find(|a| a["email"] == calls[0]))
        .expect("drained account in admin output");
    assert_eq!(drained["failureCount"], 1);
    assert!(
        drained["lastError"]
            .as_str()
            .is_some_and(|e| e.starts_with("billing:")),
        "failure must be classified billing, got {:?}",
        drained["lastError"]
    );
    // the sibling that served the request shows no failure
    let served = admin["providers"]["commandcode"]["accounts"]
        .as_array()
        .and_then(|accounts| accounts.iter().find(|a| a["email"] == calls[1]))
        .expect("serving account in admin output");
    assert_eq!(served["failureCount"], 0);
    // One request, one outcome: the billing marker adds the cooldown, not
    // a second failure (ARCHITECTURE, "A counter counts outcomes, never
    // attempts"). Exact counts, not balance: a double-count now adds a
    // request and a failure together, so it balances and only the tuple
    // catches it.
    let requests = drained["totalRequests"].as_i64().expect("requests");
    let ok = drained["totalSuccesses"].as_i64().expect("ok");
    let failed = drained["totalFailures"].as_i64().expect("failed");
    assert_eq!(
        (requests, ok, failed),
        (1, 0, 1),
        "a billing rejection counted twice: {requests} requests, {ok} ok, {failed} failed"
    );
    // The cooldown it justifies is still applied.
    assert_eq!(
        drained["available"], false,
        "the drained account kept serving"
    );
}

#[tokio::test]
async fn v1_models_carries_per_model_metadata_additively() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(ModelsUpstream::default()),
    );

    let request = |_app: &axum::Router| {
        axum::http::Request::builder()
            .uri("/v1/models")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap()
    };
    let mut entry = Value::Null;
    for _ in 0..50 {
        let (status, body) = json_response(app.clone(), request(&app)).await;
        assert_eq!(status, 200);
        entry = body["data"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["id"] == "groq/llama-3.3-70b-versatile")
            })
            .cloned()
            .unwrap_or(Value::Null);
        if !entry.is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The base OpenAI fields are untouched...
    assert_eq!(entry["id"], "groq/llama-3.3-70b-versatile");
    assert_eq!(entry["object"], "model");
    assert_eq!(entry["owned_by"], "groq");
    // ...the metadata the upstream published is present...
    assert_eq!(entry["context_window"], 131_072);
    assert_eq!(entry["max_output_tokens"], 32_768);
    assert_eq!(entry["input_modalities"], json!(["text"]));
    assert_eq!(entry["pricing"]["input_per_million"], 0.59);
    assert_eq!(entry["pricing"]["output_per_million"], 0.79);
    // ...and rates the upstream did not publish are omitted, not zeroed.
    assert!(entry["pricing"].get("cache_read_per_million").is_none());
    assert!(entry["pricing"].get("cache_write_per_million").is_none());
}

#[tokio::test]
async fn admin_reload_picks_up_a_newly_saved_key_for_a_configured_provider() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save first key");
    let upstream = Arc::new(GenericUpstream::default());
    let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

    // A second key lands on disk while the relay is running.
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "gsk-second".to_string(),
            refresh_token: String::new(),
            email: "key-87654321".to_string(),
            expires_at: String::new(),
            account_uuid: "acct-groq-2".to_string(),
            provider: ProviderId::generic("groq"),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save second key");

    let (status, reloaded) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        reloaded["reloaded"]["groq"]["added"],
        json!(["key-87654321"])
    );

    let (status, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(accounts["providers"]["groq"]["account_count"], 2);
}

#[tokio::test]
async fn the_api_is_served_at_v1_and_at_a_doubled_v1() {
    // An Anthropic SDK pointed at a `.../v1` base URL asks for `/v1/v1/messages`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);
    let get = |uri: &str| {
        axum::http::Request::builder()
            .uri(uri)
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap()
    };
    let post = |uri: &str| {
        let body =
            json!({"model": "claude-opus-5", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]})
                .to_string();
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", body.len().to_string())
            .body(Body::from(body))
            .unwrap()
    };

    let (single, _) = json_response(app.clone(), get("/v1/models")).await;
    let (doubled, _) = json_response(app.clone(), get("/v1/v1/models")).await;
    assert_eq!(single, 200);
    assert_eq!(doubled, 200);

    let (single, _) = json_response(app.clone(), post("/v1/messages")).await;
    let (doubled, _) = json_response(app.clone(), post("/v1/v1/messages")).await;
    assert_eq!(single, doubled, "both prefixes reach the same handler");

    let response = app
        .oneshot(get("/v1/v1/v1/models"))
        .await
        .expect("response");
    assert_eq!(
        response.status().as_u16(),
        404,
        "only one duplicate is tolerated"
    );
}

struct VersionedUpstream {
    inner: FakeUpstream,
    fetches: Mutex<u32>,
    result: CliVersions,
}

impl VersionedUpstream {
    fn shipping(claude: &str, codex: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: FakeUpstream::default(),
            fetches: Mutex::new(0),
            result: CliVersions {
                claude: claude.parse().ok(),
                codex: codex.parse().ok(),
            },
        })
    }

    async fn fetched(&self) {
        for _ in 0..100 {
            if *self.fetches.lock().expect("fetches lock") > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the first fetch runs at startup");
    }
}

impl UpstreamClient for VersionedUpstream {
    fn generic_chat(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.inner.generic_chat(request)
    }
    fn generic_chat_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        self.inner.generic_chat_stream(request)
    }
    fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.inner.anthropic_messages(request)
    }
    fn anthropic_messages_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        self.inner.anthropic_messages_stream(request)
    }
    fn anthropic_count_tokens(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.inner.anthropic_count_tokens(request)
    }
    fn codex_responses(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.inner.codex_responses(request)
    }
    fn codex_responses_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        self.inner.codex_responses_stream(request)
    }
    fn fetch_models(
        &self,
        kind: ProviderKind,
        account: AvailableAccount,
        config: Arc<Config>,
    ) -> ModelsFuture {
        self.inner.fetch_models(kind, account, config)
    }
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        *self.fetches.lock().expect("fetches lock") += 1;
        let result = self.result.clone();
        Box::pin(async { Ok(result) })
    }
}

fn anthropic_account(dir: &std::path::Path) {
    save_token(
        dir,
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
}

fn messages_request() -> axum::http::Request<Body> {
    let body =
        json!({"model": "claude-sonnet-4-6", "messages": [{"role": "user", "content": "hi"}]})
            .to_string();
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn fetched_cli_versions_reach_the_upstream_request_and_the_cache() {
    // AC-1, AC-2 (fetched above the configured floor), AC-5 (write side)
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let upstream = VersionedUpstream::shipping("2.1.251", "0.181.0");
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    upstream.fetched().await;

    let (status, _) = json_response(app, messages_request()).await;
    assert_eq!(status, 200);
    let call = &upstream.inner.calls()[0];
    assert_eq!(call.config.cloaking.cli_version, "2.1.251");
    assert_eq!(
        call.config
            .cloaking
            .codex
            .get("cli-version")
            .map(String::as_str),
        Some("0.181.0")
    );

    let cached = CliVersions::load(&tmp.path().join("cloaking-versions.json"));
    assert_eq!(cached.claude, "2.1.251".parse().ok());
    assert_eq!(cached.codex, "0.181.0".parse().ok());
}

#[tokio::test]
async fn a_configured_version_above_the_fetched_one_is_kept() {
    // AC-2 (configured above fetched)
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let upstream = VersionedUpstream::shipping("2.1.251", "0.151.0");
    let mut pinned = config(tmp.path().to_path_buf());
    pinned.cloaking.cli_version = "9.0.0".to_string();
    let app = create_app_with_upstream(pinned, upstream.clone());
    upstream.fetched().await;

    let (status, _) = json_response(app, messages_request()).await;
    assert_eq!(status, 200);
    assert_eq!(
        upstream.inner.calls()[0].config.cloaking.cli_version,
        "9.0.0"
    );
}

#[tokio::test]
async fn a_failed_fetch_keeps_the_cached_or_baked_versions() {
    // AC-4, AC-5 (read side): FakeUpstream has no version source, so every fetch fails.
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (status, _) = json_response(app, messages_request()).await;
    assert_eq!(status, 200, "a failed fetch does not stop the relay");
    assert_eq!(upstream.calls()[0].config.cloaking.cli_version, "2.1.88");

    CliVersions {
        claude: "2.1.200".parse().ok(),
        codex: None,
    }
    .save(&tmp.path().join("cloaking-versions.json"))
    .expect("seed cache");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (status, _) = json_response(app, messages_request()).await;
    assert_eq!(status, 200);
    assert_eq!(
        upstream.calls()[0].config.cloaking.cli_version,
        "2.1.200",
        "the cache is effective before any fetch"
    );
}

#[tokio::test]
async fn a_fetch_that_parses_to_nothing_keeps_the_known_versions() {
    // AC-4: a registry body that yields no version must not move what is known,
    // in memory or on disk.
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let cache = tmp.path().join("cloaking-versions.json");
    CliVersions {
        claude: "2.1.200".parse().ok(),
        codex: "0.180.0".parse().ok(),
    }
    .save(&cache)
    .expect("seed cache");
    let upstream = VersionedUpstream::shipping("not-a-version", "nightly");
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    upstream.fetched().await;

    let (status, _) = json_response(app, messages_request()).await;
    assert_eq!(status, 200);
    let call = &upstream.inner.calls()[0];
    assert_eq!(call.config.cloaking.cli_version, "2.1.200");
    assert_eq!(
        call.config
            .cloaking
            .codex
            .get("cli-version")
            .map(String::as_str),
        Some("0.180.0")
    );
    let kept = CliVersions::load(&cache);
    assert_eq!(kept.claude, "2.1.200".parse().ok());
    assert_eq!(kept.codex, "0.180.0".parse().ok());
}

/// ARCHITECTURE, "A counter counts outcomes, never attempts": a client that hangs
/// up mid-stream still made a request. The outcome is recorded after the
/// yield loop, so dropping the body skips it and the attempt leaks.
#[tokio::test]
async fn a_client_disconnect_mid_stream_still_reaches_an_outcome() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "a@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-a".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-5",
                        "stream": true,
                        "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), 200);

    // Read one frame, then hang up — the client is gone before the
    // stream completes.
    let mut body = response.into_body().into_data_stream();
    let _first = futures_util::StreamExt::next(&mut body).await;
    drop(body);
    // Let any drop-time accounting run.
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let (status, snapshot) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let account = &snapshot["providers"]["anthropic"]["accounts"][0];
    let requests = account["totalRequests"].as_i64().expect("requests");
    let ok = account["totalSuccesses"].as_i64().expect("ok");
    let failed = account["totalFailures"].as_i64().expect("failed");
    // Exact counts, not balance: with the `Drop` guard removed nothing is
    // recorded at all, and 0/0/0 balances. The tuple is what fails.
    assert_eq!(
        (requests, ok, failed),
        (1, 0, 1),
        "a disconnected stream did not reach an outcome: \
         {requests} requests, {ok} ok, {failed} failed"
    );
    // The account was serving a 2xx stream when the client hung up: that
    // is not its fault, so it keeps its health and its place in rotation.
    assert_eq!(
        account["available"], true,
        "a client disconnect cooled the account down"
    );
    assert_eq!(
        account["failureCount"], 0,
        "a client disconnect opened a failure streak"
    );
}

/// ARCHITECTURE, "A counter counts outcomes, never attempts", on the request paths
/// rather than on the manager: a 501 refusal counts its attempt as a
/// failed request, and leaves the account's health alone so rotation
/// still offers it.
#[tokio::test]
async fn a_501_refusal_reconciles_and_spares_the_account() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app = create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream);

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            // Responses, because Messages is served now: a configured
            // endpoint answers Chat Completions and the relay translates
            // onto it. Responses is the dialect still refused.
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({"model": "groq/llama-3.3-70b", "input": "hi"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 501);

    let (status, snapshot) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let account = &snapshot["providers"]["groq"]["accounts"][0];
    let requests = account["totalRequests"].as_i64().expect("requests");
    let ok = account["totalSuccesses"].as_i64().expect("ok");
    let failed = account["totalFailures"].as_i64().expect("failed");
    assert_eq!(
        requests,
        ok + failed,
        "a 501 refusal leaked its attempt: {requests} requests, {ok} ok, {failed} failed"
    );
    // A refusal is not the account's fault: no cooldown, still available.
    assert_eq!(
        account["available"], true,
        "a refusal cooled the account down"
    );
    assert_eq!(
        account["failureCount"], 0,
        "a refusal opened a failure streak"
    );
    // And the daily bucket agrees with the cumulative counters.
    let day = &account["days"][0];
    assert_eq!(
        day["requests"].as_i64().expect("day requests"),
        day["successes"].as_i64().expect("day ok") + day["failures"].as_i64().expect("day failed"),
        "the daily bucket disagrees: {day}"
    );
}

/// An upstream that rejects the body: the most common non-account
/// failure, and the one that used to record no outcome at all.
#[derive(Default)]
struct RejectingUpstream;

impl UpstreamClient for RejectingUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::BAD_REQUEST,
                body: json!({"error": {"message": "context length exceeded"}}),
            })
        })
    }

    fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("not exercised")
    }
    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("not exercised")
    }
    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        unreachable!("not exercised")
    }
    fn fetch_cli_versions(&self) -> CliVersionsFuture {
        unreachable!("not exercised")
    }
}

/// ARCHITECTURE, "A counter counts outcomes, never attempts": an upstream 400 is
/// the client's fault, not the account's. It counts as a failed request
/// so the panels reconcile, and leaves the account in rotation.
#[tokio::test]
async fn an_upstream_400_reconciles_and_spares_the_account() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(RejectingUpstream),
    );

    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "groq/llama-3.3-70b",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);

    let (status, snapshot) = json_response(
        app,
        axum::http::Request::builder()
            .method("GET")
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let account = &snapshot["providers"]["groq"]["accounts"][0];
    let requests = account["totalRequests"].as_i64().expect("requests");
    let ok = account["totalSuccesses"].as_i64().expect("ok");
    let failed = account["totalFailures"].as_i64().expect("failed");
    // Exact counts, not balance: with the refusal call removed nothing is
    // recorded and 0/0/0 balances.
    assert_eq!(
        (requests, ok, failed),
        (1, 0, 1),
        "an upstream 400 did not reach an outcome: \
         {requests} requests, {ok} ok, {failed} failed"
    );
    assert_eq!(
        account["available"], true,
        "a client's bad body cooled the account"
    );
    assert_eq!(
        account["failureCount"], 0,
        "a client's bad body opened a streak"
    );
}

/// AC-6, for real rather than in simulation: six requests in flight at
/// once on one Account, driven concurrently through the router.
///
/// Every other test in this suite calls the recorders in sequence, which
/// is exactly the shape that let a per-account `bool` pass five review
/// rounds while destroying a concurrent success along with its tokens.
/// The counters must show six requests and six successes, and no bucket
/// may disagree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn six_concurrent_requests_each_count_exactly_once() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream);

    let mut inflight = Vec::new();
    for _ in 0..6 {
        let app = app.clone();
        inflight.push(tokio::spawn(async move {
            json_response(
                app,
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("authorization", "Bearer sk-test")
                    .header("content-type", "application/json")
                    .header("content-length", "1")
                    .body(Body::from(
                        json!({
                            "model": "claude-sonnet-4-6",
                            "messages": [{"role": "user", "content": "hi"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
        }));
    }
    for task in inflight {
        let (status, _) = task.await.expect("request panicked");
        assert_eq!(status, 200, "a concurrent request did not succeed");
    }

    let usage: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("anthropic").join("usage.json"))
            .expect("usage file"),
    )
    .expect("usage json");
    let account = usage
        .as_object()
        .expect("accounts")
        .values()
        .next()
        .expect("one account");
    let requests = account["total_requests"].as_i64().expect("requests");
    let ok = account["total_successes"].as_i64().expect("ok");
    let failed = account["total_failures"].as_i64().expect("failed");
    assert_eq!(
        (requests, ok, failed),
        (6, 6, 0),
        "six concurrent requests counted as {requests}/{ok}/{failed}"
    );
    for (date, day) in account["days"].as_object().expect("days") {
        let day_requests = day["requests"].as_i64().expect("day requests");
        let day_ok = day["successes"].as_i64().unwrap_or(0);
        let day_failed = day["failures"].as_i64().unwrap_or(0);
        assert_eq!(
            day_requests,
            day_ok + day_failed,
            "bucket {date} disagrees: {day}"
        );
    }
}

/// The vendor is asked for the id the client named, suffix and all: the relay removes the
/// `<provider>/` prefix and nothing else. This test replaces the one that pinned the
/// opposite, when a trailing `:high` was stripped before the vendor saw it — if that strip
/// comes back, this fails on both the names asked for and the usage rows.
#[tokio::test]
async fn a_model_id_reaches_the_vendor_whole_and_keys_its_own_usage_row() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "anthropic-access".to_string(),
            refresh_token: "anthropic-refresh".to_string(),
            email: "anthropic@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "acct-anthropic".to_string(),
            provider: ProviderId::anthropic(),
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        },
    )
    .expect("save token");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    for model in ["claude-sonnet-4-6", "claude-sonnet-4-6:high"] {
        let (status, _) = json_response(
            app.clone(),
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer sk-test")
                .header("content-type", "application/json")
                .header("content-length", "1")
                .body(Body::from(
                    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{model} did not succeed");
    }

    let asked: Vec<String> = upstream
        .calls()
        .iter()
        .filter_map(|call| {
            call.body
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        asked,
        vec![
            "claude-sonnet-4-6".to_string(),
            "claude-sonnet-4-6:high".to_string()
        ],
        "the id was rewritten on its way to the vendor"
    );

    let usage: Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.path().join("anthropic").join("usage.json"))
            .expect("usage file"),
    )
    .expect("usage json");
    let models = usage
        .as_object()
        .expect("accounts")
        .values()
        .next()
        .expect("one account")
        .get("models")
        .and_then(Value::as_object)
        .expect("models");
    let mut names: Vec<&String> = models.keys().collect();
    names.sort();
    assert_eq!(
        names,
        vec!["claude-sonnet-4-6", "claude-sonnet-4-6:high"],
        "the counter keyed on something other than the id the vendor was asked for: {names:?}"
    );
}

struct GrokUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl GrokUpstream {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl UpstreamClient for GrokUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("generic chat not used in grok tests")
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("generic stream not used in grok tests")
    }

    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used in grok tests")
    }

    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used in grok tests")
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in grok tests")
    }

    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used in grok tests")
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in grok tests")
    }

    fn fetch_models(
        &self,
        kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        assert_eq!(kind, ProviderKind::Grok);
        Box::pin(async { Ok(FetchedModels::new(vec![])) })
    }

    fn grok_chat(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: GrokUpstream::default_json_body(),
            })
        })
    }

    fn grok_chat_stream(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(
                        b"data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"thin\"}}]}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"pong\"}}]}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":211,\"completion_tokens\":1,\"total_tokens\":371}}\n\n",
                    )),
                    Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                ])),
            })
        })
    }
}

impl GrokUpstream {
    fn default_json_body() -> Value {
        json!({
            "id": "chatcmpl_grok",
            "object": "chat.completion",
            "created": 1_789_015_110u64,
            "model": "grok-4.6-build",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "pong",
                    "reasoning_content": "the user asked for pong"
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 211, "completion_tokens": 1, "total_tokens": 371}
        })
    }
}

fn save_grok_account(dir: &std::path::Path) {
    save_token(
        dir,
        &TokenData {
            access_token: "grok-session-token".to_string(),
            refresh_token: "grok-refresh".to_string(),
            email: "grok@example.com".to_string(),
            expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_uuid: "principal-1".to_string(),
            provider: ProviderId::grok(),
            id_token: None,
            last_refresh_at: None,
            plan_type: Some("tier-3".to_string()),
            project_id: None,
        },
    )
    .expect("save grok token");
}

#[tokio::test]
async fn grok_pool_serves_chat_completions_and_passes_reasoning_through() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok-4.6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}],
                    "reasoning_effort": "low"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    // The upstream's reply leaves untouched: content, reasoning_content and all.
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"],
        "the user asked for pong"
    );
    assert_eq!(body["usage"]["prompt_tokens"], 211);

    let calls = upstream.calls.lock().expect("calls lock");
    let request = calls.first().expect("one grok upstream call");
    assert_eq!(request.body["model"], "grok-4.6");
    assert_eq!(request.body["stream"], false);
    assert_eq!(request.body["reasoning_effort"], "low");
    assert_eq!(
        request.body["messages"][0]["content"],
        "reply exactly: pong"
    );
    assert_eq!(request.account.token.access_token, "grok-session-token");
}

#[tokio::test]
async fn grok_messages_route_translates_onto_chat_and_back() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok/grok-4.6",
                    "max_tokens": 64,
                    "system": "You are terse.",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    // The reply left in the dialect the client asked in.
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["thinking"], "the user asked for pong");
    assert_eq!(body["content"][1]["type"], "text");
    assert_eq!(body["content"][1]["text"], "pong");

    let calls = upstream.calls.lock().expect("calls lock");
    let request = calls.first().expect("one grok upstream call");
    // The request left in the chat dialect, with the prefix stripped.
    assert_eq!(request.body["model"], "grok-4.6");
    assert_eq!(request.body["max_tokens"], 64);
    assert_eq!(request.body["messages"][0]["role"], "system");
    assert_eq!(request.body["messages"][0]["content"], "You are terse.");
    assert_eq!(request.body["messages"][1]["role"], "user");
}

#[tokio::test]
async fn grok_chat_stream_passes_chunks_through_with_reasoning_deltas() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok-4.6",
                    "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("\"reasoning_content\":\"thin\""), "{body}");
    assert!(body.contains("\"content\":\"pong\""), "{body}");
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
}

#[tokio::test]
async fn grok_responses_route_translates_onto_chat_and_back() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok/grok-4.6",
                    "instructions": "You are terse.",
                    "max_output_tokens": 64,
                    "reasoning": {"effort": "low"},
                    "input": [
                        {"role": "user", "content": [{"type": "input_text", "text": "reply exactly: pong"}]}
                    ]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    // The reply left as a Responses object: reasoning item, then the message.
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["type"], "reasoning");
    assert_eq!(
        body["output"][0]["summary"][0]["text"],
        "the user asked for pong"
    );
    assert_eq!(body["output"][1]["type"], "message");
    assert_eq!(body["output"][1]["content"][0]["type"], "output_text");
    assert_eq!(body["output"][1]["content"][0]["text"], "pong");
    assert_eq!(body["usage"]["input_tokens"], 211);
    assert_eq!(body["usage"]["output_tokens"], 1);

    let calls = upstream.calls.lock().expect("calls lock");
    let request = calls.first().expect("one grok upstream call");
    // The request left in the chat dialect.
    assert_eq!(request.body["model"], "grok-4.6");
    assert_eq!(request.body["max_tokens"], 64);
    assert_eq!(request.body["reasoning_effort"], "low");
    let messages = request.body["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "You are terse.");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "reply exactly: pong");
}

#[tokio::test]
async fn grok_responses_stream_translates_chat_chunks_into_response_events() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok-4.6",
                    "stream": true,
                    "input": "reply exactly: pong"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("\"type\":\"response.created\""), "{body}");
    assert!(
        body.contains("\"type\":\"response.reasoning_text.delta\""),
        "{body}"
    );
    assert!(body.contains("\"delta\":\"thin\""), "{body}");
    assert!(
        body.contains("\"type\":\"response.output_text.delta\""),
        "{body}"
    );
    assert!(body.contains("\"delta\":\"pong\""), "{body}");
    // Items close as they switch; the reasoning item's summary carries its text.
    assert!(body.contains("\"text\":\"thin\""), "{body}");
    assert!(body.contains("\"type\":\"response.completed\""), "{body}");
    assert!(body.contains("\"status\":\"completed\""), "{body}");
    assert!(body.contains("\"input_tokens\":211"), "{body}");
    // The Responses dialect ends at response.completed; no chat [DONE] leaks.
    assert!(!body.contains("[DONE]"), "{body}");
}

#[tokio::test]
async fn admin_reload_picks_up_a_relogged_grok_token_without_a_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_grok_account(tmp.path());
    let upstream = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    // A fresh `pengepul login --provider grok` replaces the credential on disk
    // while the relay is running (the token it mints carries scopes the old
    // one lacked).
    let relogged = TokenData {
        access_token: "grok-relogged-token".to_string(),
        refresh_token: "grok-refresh-2".to_string(),
        email: "grok@example.com".to_string(),
        expires_at: "2030-01-01T00:00:00Z".to_string(),
        account_uuid: "principal-1".to_string(),
        provider: ProviderId::grok(),
        id_token: None,
        last_refresh_at: None,
        plan_type: Some("tier-3".to_string()),
        project_id: None,
    };
    save_token(tmp.path(), &relogged).expect("save relogged token");

    let (status, reloaded) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    // The regression: grok was absent from the reload list, so this reported
    // the account as changed nowhere and the relay kept the stale credential.
    assert_eq!(
        reloaded["reloaded"]["grok"]["updated"],
        json!(["grok@example.com"])
    );

    // And the very next request spends the reloaded token, not the old one.
    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "grok-4.6",
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let calls = upstream.calls.lock().expect("calls lock");
    assert_eq!(
        calls
            .last()
            .expect("one grok call")
            .account
            .token
            .access_token,
        "grok-relogged-token"
    );
}

/// An upstream whose prompt cache lives per Account, the way every real one's does.
///
/// A prefix warmed on one Account reads cold on another, and the split is reported in
/// `prompt_tokens_details.cached_tokens` exactly as the real dialects report it. A test
/// can therefore assert what a turn actually re-billed, rather than asserting which
/// affinity key was computed and trusting that caching follows from it.
#[derive(Default)]
struct PerAccountCacheUpstream {
    /// Accounts whose every request is rejected with 401.
    failing: Mutex<HashSet<String>>,
    /// `(account, prefix)` pairs this upstream has already cached.
    warmed: Mutex<HashSet<(String, String)>>,
    /// One entry per *served* request: account, prompt tokens, cached tokens. A
    /// rejected attempt is not recorded — it served nothing.
    served: Mutex<Vec<(String, u64, u64)>>,
}

/// Every prompt is this long. The number is arbitrary; only its split into cached and
/// re-billed carries meaning, and any real prefix is far above the minimum cacheable
/// unit at every upstream.
const PROMPT_TOKENS: u64 = 4_096;

impl PerAccountCacheUpstream {
    /// The cacheable prefix of a request: its first message, which is the stable
    /// opening both OpenAI-shaped dialects put at the front.
    fn prefix_of(body: &Value) -> String {
        body.get("messages")
            .and_then(|messages| messages.get(0))
            .and_then(|first| first.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn served(&self) -> Vec<(String, u64, u64)> {
        self.served.lock().expect("served lock").clone()
    }
}

impl UpstreamClient for PerAccountCacheUpstream {
    fn generic_chat(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let email = request.account.token.email.clone();
        let prefix = Self::prefix_of(&request.body);

        if self.failing.lock().expect("failing lock").contains(&email) {
            return Box::pin(async move {
                Ok(UpstreamJsonResponse {
                    quota: None,
                    retry_hint: None,
                    status: axum::http::StatusCode::UNAUTHORIZED,
                    body: json!({"error": {
                        "message": "invalid api key",
                        "type": "authentication_error"
                    }}),
                })
            });
        }

        // Warm or cold: has *this* Account ever seen *this* prefix?
        let warm = !self
            .warmed
            .lock()
            .expect("warmed lock")
            .insert((email.clone(), prefix));
        let cached_tokens = if warm { PROMPT_TOKENS } else { 0 };
        self.served
            .lock()
            .expect("served lock")
            .push((email, PROMPT_TOKENS, cached_tokens));

        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "chatcmpl_peraccountcache",
                    "object": "chat.completion",
                    "model": "gpt-5.6-sol",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": PROMPT_TOKENS,
                        "completion_tokens": 1,
                        "total_tokens": PROMPT_TOKENS + 1,
                        "prompt_tokens_details": {"cached_tokens": cached_tokens}
                    }
                }),
            })
        })
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("stream not used in the affinity cache test")
    }
    fn anthropic_messages(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic not used in the affinity cache test")
    }
    fn anthropic_messages_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic stream not used in the affinity cache test")
    }
    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("count_tokens not used in the affinity cache test")
    }
    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("codex not used in the affinity cache test")
    }
    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("codex stream not used in the affinity cache test")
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

/// One conversation's identity as the relay sees it: the `prompt_cache_key` it carries
/// (if any), and the opening of its message list.
type ChatConversation = (Option<&'static str>, &'static str);

/// Which signal tells the relay that two Chat Completions conversations are two
/// conversations. Both must work on their own, and the `BodyKey` half is not
/// hypothetical: measured through the provider's production model configs
/// (`pi-pengepul-provider`, `test/affinity-wire.test.ts`), pi emits
/// `prompt_cache_key` on this dialect when cache retention resolves to long, which is
/// how the operator's own environment is configured (`PI_CACHE_RETENTION=long`). The
/// `DerivedPrefix` half is what covers every client that sends nothing.
#[derive(Clone, Copy)]
enum ChatIdentity {
    /// Distinct `prompt_cache_key`, byte-identical openings.
    BodyKey,
    /// No `prompt_cache_key`, distinct openings.
    DerivedPrefix,
}

impl ChatIdentity {
    fn label(self) -> &'static str {
        match self {
            Self::BodyKey => "prompt_cache_key",
            Self::DerivedPrefix => "derived prefix",
        }
    }

    /// The identity of each conversation. Exactly one of the two fields varies between
    /// them, so the variant proves which signal was load-bearing.
    fn pair(self) -> (ChatConversation, ChatConversation) {
        match self {
            Self::BodyKey => (
                (Some("sess-alpha"), "one shared opening"),
                (Some("sess-bravo"), "one shared opening"),
            ),
            Self::DerivedPrefix => ((None, "alpha opening"), (None, "bravo opening")),
        }
    }
}

/// One turn of a Chat Completions conversation: an opening, then the turn.
///
/// `model` and `tools` are identical in every body off this helper. That is the point:
/// those, plus a `system` field a Chat body does not have, are all the pre-fix affinity
/// key read, so two conversations built this way were one key to it.
fn chat_turn_request(
    cache_key: Option<&str>,
    opening: &str,
    turn: &str,
) -> axum::http::Request<Body> {
    let mut body = json!({
        "model": "commandcode/gpt-5.6-sol",
        "tools": [{"type": "function", "function": {"name": "read_file"}}],
        "messages": [
            {"role": "developer", "content": opening},
            {"role": "user", "content": turn}
        ]
    });
    if let Some(key) = cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", "1024")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Warm two conversations, fail one conversation's account, and check what the *other*
/// conversation's next turn cost.
///
/// The regression this measures: for a Chat Completions body there is no top-level
/// `system`, so the pre-fix key reduced to `{tools, model}` — which every conversation
/// on that model shares. `account_for` then held ONE affinity entry for all of them, so
/// a failure on the account holding it re-pinned all of them at once, and each re-read
/// its prefix cold on an account that had never seen it. Measured on the live relay
/// before the fix: one deepseek conversation split 656/96 across two accounts, and a
/// turn arriving four seconds after the previous one re-billed 17,429 tokens. A
/// four-second gap is not a TTL expiry; it is a different account.
async fn assert_failover_does_not_re_bill_a_sibling(signal: ChatIdentity) {
    let label = signal.label();
    let ((alpha_key, alpha_open), (bravo_key, bravo_open)) = signal.pair();
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90"))
        .expect("save first key");
    save_token(tmp.path(), &static_key_token("commandcode", "key-d792179a"))
        .expect("save second key");
    let upstream = Arc::new(PerAccountCacheUpstream::default());
    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        upstream.clone(),
    );

    for (key, opening) in [(alpha_key, alpha_open), (bravo_key, bravo_open)] {
        let (status, _) =
            json_response(app.clone(), chat_turn_request(key, opening, "turn one")).await;
        assert_eq!(status, 200, "[{label}] a first turn should succeed");
    }

    let first = upstream.served();
    assert_eq!(
        first.len(),
        2,
        "[{label}] two conversations, two served requests"
    );
    let alpha_account = first[0].0.clone();
    let bravo_account = first[1].0.clone();
    assert_eq!(
        first[0].2, 0,
        "[{label}] the Pool's first request cannot be cached"
    );
    // Bravo's may not be zero: the two conversations start on the same Account now
    // (AC-2, AC-6), so when they share an opening the second one reads the prefix the
    // first one already wrote. That is the cache the order is trying to keep, not a
    // collapse — only the failure below distinguishes them.

    // Alpha's account starts rejecting. Its next turn must move; bravo's must not.
    upstream
        .failing
        .lock()
        .expect("failing lock")
        .insert(alpha_account.clone());

    let (status, _) = json_response(
        app.clone(),
        chat_turn_request(alpha_key, alpha_open, "turn two"),
    )
    .await;
    assert_eq!(status, 200, "[{label}] alpha should fail over, not fail");

    // Alpha's account is healthy again upstream, and its Cooldown is cleared the way an
    // operator clears one. Bravo never moved: its next turn goes back to the account that
    // still holds its prefix, even though alpha failed over to the other one.
    upstream.failing.lock().expect("failing lock").clear();
    let (status, body) = toggle(
        app.clone(),
        "enable",
        json!({"provider": "commandcode", "account": alpha_account}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 200, "[{label}] clearing the cooldown: {body}");

    let (status, _) = json_response(
        app.clone(),
        chat_turn_request(bravo_key, bravo_open, "turn two"),
    )
    .await;
    assert_eq!(status, 200, "[{label}] bravo should be unaffected");

    let after = upstream.served();
    assert_eq!(
        after.len(),
        4,
        "[{label}] a rejected attempt serves nothing, so it is not recorded: {after:?}"
    );
    let (alpha_account_two, _, alpha_cached) = after[2].clone();
    let (bravo_account_two, _, bravo_cached) = after[3].clone();

    // The symptom, asserted directly.
    assert_eq!(
        bravo_cached, PROMPT_TOKENS,
        "[{label}] bravo re-billed its prefix ({bravo_cached} cached of {PROMPT_TOKENS}) \
         because another conversation failed over"
    );
    assert_eq!(
        bravo_account_two, bravo_account,
        "[{label}] bravo was moved off its account by alpha's failure"
    );

    // The failover was real, so the assertions above are not vacuous. `alpha_cached`
    // is deliberately not asserted: this upstream is content-addressed like a real
    // prefix cache, so when the two conversations share an opening the destination
    // account already holds it and alpha legitimately re-reads nothing.
    assert_ne!(
        alpha_account_two, alpha_account,
        "[{label}] alpha did not actually move, so this test proves nothing"
    );
    let _ = alpha_cached;

    // Both conversations started on the same account, which is now the contract: with no
    // Priority configured and no quota reading, the Account key breaks the tie (AC-2, AC-6).
    assert_eq!(
        alpha_account, bravo_account,
        "[{label}] two new conversations of one Pool did not share the preferred account"
    );
}

#[tokio::test]
async fn one_chat_conversation_failing_over_does_not_re_bill_another() {
    assert_failover_does_not_re_bill_a_sibling(ChatIdentity::BodyKey).await;
    assert_failover_does_not_re_bill_a_sibling(ChatIdentity::DerivedPrefix).await;
}

#[tokio::test]
async fn admin_accounts_lists_a_record_whose_credential_is_gone() {
    // usage-after-removal AC-2 and AC-7: the payload's `accounts` array holds a record
    // with no credential, `account_count` is that array's length rather than a separate
    // count, and the entry carries the field names every account entry carries — so no
    // reader needs a second shape and no view needs a second rule.
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90")).expect("save key");
    let provider_dir = tmp.path().join("commandcode");
    std::fs::create_dir_all(&provider_dir).expect("provider dir");
    std::fs::write(
        provider_dir.join("usage.json"),
        json!({
            "key-4f84698d": {
                "total_requests": 7,
                "total_successes": 7,
                "total_input_tokens": 2_000,
                "days": {}
            }
        })
        .to_string(),
    )
    .expect("write usage");

    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        Arc::new(FakeUpstream::default()),
    );
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, 200);
    let provider = &body["providers"]["commandcode"];
    let accounts = provider["accounts"]
        .as_array()
        .expect("accounts array")
        .clone();
    assert_eq!(accounts.len(), 2, "both records are listed: {body}");
    assert_eq!(
        provider["account_count"], 2,
        "the count must be the list it counts: {body}"
    );

    let gone = accounts
        .iter()
        .find(|account| account["email"] == "key-4f84698d")
        .expect("the record whose credential is gone");
    assert_eq!(gone["totalRequests"], 7);
    assert_eq!(gone["totalInputTokens"], 2_000);
    assert_eq!(gone["available"], false);
    assert_eq!(gone["cooldownUntil"], 0.0);
    assert_eq!(gone["failureCount"], 0);
    assert!(gone["lastError"].is_null());
    assert!(gone["models"].is_array());
    assert!(gone["days"].is_array());

    let served = accounts
        .iter()
        .find(|account| account["email"] == "key-90445c90")
        .expect("the account holding the credential");
    assert_eq!(served["available"], true);

    // One shape, not two: a reader that sums or lists these entries must not need a
    // second field table, so the entries carry the same keys (AC-7). The vocabulary is
    // spelled out rather than compared entry to entry: a field added or renamed on both
    // branches would pass a comparison and still be a shape change.
    let mut live_keys: Vec<&String> = served.as_object().expect("entry object").keys().collect();
    live_keys.sort();
    assert_eq!(
        live_keys,
        [
            "available",
            "cooldownUntil",
            "days",
            // disable-an-account AC-11
            "disabled",
            "email",
            "expiresAt",
            "failureCount",
            "lastError",
            "lastFailureAt",
            "lastRefreshAt",
            "lastSuccessAt",
            "models",
            "planType",
            // account-priority AC-7
            "priority",
            "prioritySource",
            "quota",
            "refreshing",
            "totalCacheCreation1hInputTokens",
            "totalCacheCreationInputTokens",
            "totalCacheReadInputTokens",
            "totalFailures",
            "totalInputTokens",
            "totalOutputTokens",
            "totalReasoningOutputTokens",
            "totalRequests",
            "totalSuccesses",
        ],
        "the account entry's field vocabulary changed"
    );
    let mut gone_keys: Vec<&String> = gone.as_object().expect("entry object").keys().collect();
    gone_keys.sort();
    assert_eq!(
        gone_keys, live_keys,
        "a record without a credential carries a different shape"
    );
}

// ---------------------------------------------------------------------------
// disable-an-account AC-6, AC-14
// ---------------------------------------------------------------------------

fn groq_key(id: &str) -> TokenData {
    TokenData {
        email: id.to_string(),
        access_token: format!("gsk-{id}"),
        ..groq_key_token()
    }
}

async fn toggle(app: axum::Router, action: &str, body: Value, key: Option<&str>) -> (u16, Value) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/admin/accounts/{action}"))
        .header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    json_response(app, request.body(Body::from(body.to_string())).unwrap()).await
}

async fn listed(app: axum::Router, provider: &str, id: &str) -> Value {
    let (status, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    accounts["providers"][provider]["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|account| account["email"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id} not listed under {provider}: {accounts}"))
}

#[tokio::test]
async fn admin_disable_and_enable_toggle_an_account() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key("key-1")).expect("save");
    save_token(tmp.path(), &groq_key("key-2")).expect("save");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(GenericUpstream::default()),
    );

    let (status, body) = toggle(
        app.clone(),
        "disable",
        json!({"account": "key-1"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "account": "key-1",
            "provider": "groq",
            "outcome": "disabled",
            "enabled_left": 1,
            "needs_login": false,
            "login": "pengepul login --provider groq --key <key>"
        })
    );
    assert_eq!(listed(app.clone(), "groq", "key-1").await["disabled"], true);

    let (status, body) = toggle(
        app.clone(),
        "enable",
        json!({"account": "key-1"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["outcome"], "enabled");
    assert_eq!(listed(app, "groq", "key-1").await["disabled"], false);
}

#[tokio::test]
async fn admin_toggle_needs_the_local_api_key() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key("key-1")).expect("save");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(GenericUpstream::default()),
    );

    let (status, _) = toggle(app.clone(), "disable", json!({"account": "key-1"}), None).await;
    assert_eq!(status, 401);
    let (status, _) = toggle(
        app.clone(),
        "disable",
        json!({"account": "key-1"}),
        Some("wrong"),
    )
    .await;
    assert_eq!(status, 403, "the relay's answer to a wrong key");
    assert_eq!(listed(app, "groq", "key-1").await["disabled"], false);
}

#[tokio::test]
async fn admin_toggle_resolves_the_provider_from_the_id() {
    // AC-6: inferred when one Pool holds the id, refused naming both when two do.
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key("shared")).expect("save groq");
    save_token(tmp.path(), &groq_key("key-2")).expect("save groq");
    let mut cfg = config_with_groq(tmp.path().to_path_buf());
    cfg.providers.insert(
        "cerebras".to_string(),
        pengepul::config::ConfiguredProvider {
            base_url: "https://cerebras.example/v1".to_string(),
            models: std::collections::BTreeMap::new(),
        },
    );
    save_token(
        tmp.path(),
        &TokenData {
            provider: ProviderId::generic("cerebras"),
            ..groq_key("shared")
        },
    )
    .expect("save cerebras");
    let app = create_app_with_upstream(cfg, Arc::new(GenericUpstream::default()));

    let (status, body) = toggle(
        app.clone(),
        "disable",
        json!({"account": "shared"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("cerebras") && message.contains("groq") && message.contains("--provider"),
        "{message}"
    );

    let (status, body) = toggle(
        app.clone(),
        "disable",
        json!({"account": "shared", "provider": "groq"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["provider"], "groq");
    assert_eq!(
        listed(app.clone(), "groq", "shared").await["disabled"],
        true
    );
    assert_eq!(
        listed(app.clone(), "cerebras", "shared").await["disabled"],
        false
    );

    let (status, body) = toggle(
        app.clone(),
        "disable",
        json!({"account": "nobody"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        body["error"]["message"],
        "no account nobody in any pool; `pengepul accounts` lists them"
    );

    // A mistyped pool is blamed, not the account.
    let (status, body) = toggle(
        app,
        "disable",
        json!({"account": "shared", "provider": "gorq"}),
        Some("sk-test"),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        body["error"]["message"],
        "no pool gorq; pools: anthropic, codex, grok, antigravity, cerebras, groq"
    );
}

#[tokio::test]
async fn admin_toggle_refuses_a_record_without_a_credential() {
    // AC-5
    let tmp = tempfile::tempdir().expect("tempdir");
    let gone = save_token(tmp.path(), &groq_key("key-1")).expect("save");
    save_token(tmp.path(), &groq_key("key-2")).expect("save");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(GenericUpstream::default()),
    );
    // Give the record something to carry, then take the credential away.
    std::fs::write(
        tmp.path().join("groq").join("usage.json"),
        json!({"key-1": {"total_requests": 1, "total_successes": 1}}).to_string(),
    )
    .expect("usage");
    std::fs::remove_file(gone).expect("remove");
    let (status, _) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);

    let (status, body) = toggle(app, "enable", json!({"account": "key-1"}), Some("sk-test")).await;
    assert_eq!(status, 409, "{body}");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        // groq holds static keys: the login that restores one needs `--key`.
        message.contains("pengepul login --provider groq --key <key>"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// status-is-health AC-8: the relay's all-time peak
// ---------------------------------------------------------------------------

fn today_minus(days: i64) -> String {
    (chrono::Local::now() - chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

/// Two groq keys whose usage.json holds one shared day: the relay's peak is the
/// day summed across accounts, not either account's own best.
fn relay_with_days(auth_dir: &std::path::Path, a: i64, b: i64) -> axum::Router {
    save_token(auth_dir, &groq_key("key-1")).expect("save");
    save_token(auth_dir, &groq_key("key-2")).expect("save");
    let day = today_minus(3);
    let entry = |tokens: i64| {
        json!({"total_requests": 1, "total_successes": 1, "total_input_tokens": tokens,
               "days": {day.clone(): {"requests": 1, "successes": 1, "input_tokens": tokens}}})
    };
    std::fs::write(
        auth_dir.join("groq").join("usage.json"),
        json!({"key-1": entry(a), "key-2": entry(b)}).to_string(),
    )
    .expect("usage");
    create_app_with_upstream(
        config_with_groq(auth_dir.to_path_buf()),
        Arc::new(GenericUpstream::default()),
    )
}

async fn payload(app: axum::Router) -> Value {
    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    body
}

fn stored_peak(auth_dir: &std::path::Path) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(auth_dir.join("usage-peak.json")).expect("usage-peak.json"),
    )
    .expect("parse")
}

async fn usage_peak(app: axum::Router) -> Value {
    let (status, body) = json_response(
        app,
        axum::http::Request::get("/admin/usage?days=1")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    body["peak"].clone()
}

#[tokio::test]
async fn admin_usage_raises_the_peak_without_an_accounts_read() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = relay_with_days(tmp.path(), 1, 0);
    let (status, _) = post_model(&app, "/v1/chat/completions", "groq/llama-3.3-70b").await;
    assert_eq!(status, 200);
    let peak = json!({"date": today_minus(0), "tokens": 2});
    assert_eq!(usage_peak(app).await, peak);
    assert_eq!(stored_peak(tmp.path()), peak);
}

#[tokio::test]
async fn the_relay_records_its_best_day_at_startup_and_reports_it() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = relay_with_days(tmp.path(), 700, 300);

    // Written before any request: startup is one of the two moments it updates.
    let peak = json!({"date": today_minus(3), "tokens": 1_000});
    assert_eq!(stored_peak(tmp.path()), peak);
    // A one-day report must recover the three-day-old peak even if its file is gone.
    std::fs::remove_file(tmp.path().join("usage-peak.json")).expect("remove peak");
    assert_eq!(usage_peak(app.clone()).await, peak);
    assert_eq!(stored_peak(tmp.path()), peak);
    assert_eq!(payload(app).await["peak"], peak);
}

#[tokio::test]
async fn a_stored_peak_outlives_its_buckets_and_is_never_lowered() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // A day older than the retained buckets, and higher than any of them.
    let peak = json!({"date": "2025-01-01", "tokens": 5_000});
    std::fs::write(tmp.path().join("usage-peak.json"), peak.to_string()).expect("stored");
    let app = relay_with_days(tmp.path(), 700, 300);

    assert_eq!(usage_peak(app.clone()).await, peak);
    assert_eq!(payload(app).await["peak"], peak);
    assert_eq!(stored_peak(tmp.path())["tokens"], 5_000, "lowered on disk");
}

#[tokio::test]
async fn a_relay_with_no_traffic_reports_no_peak() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key("key-1")).expect("save");
    let app = create_app_with_upstream(
        config_with_groq(tmp.path().to_path_buf()),
        Arc::new(GenericUpstream::default()),
    );

    assert!(payload(app).await["peak"].is_null());
    assert!(!tmp.path().join("usage-peak.json").exists());
}

#[tokio::test]
async fn an_unreadable_peak_file_is_left_alone() {
    // AC-8: only a missing file means "no peak". A file that cannot be parsed may hold
    // a day the buckets no longer retain, so it is never overwritten with a lower one.
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("usage-peak.json"), "{not json").expect("garbled");
    let app = relay_with_days(tmp.path(), 700, 300);

    let _ = payload(app).await;

    assert_eq!(
        std::fs::read_to_string(tmp.path().join("usage-peak.json")).expect("read"),
        "{not json",
        "an unreadable peak was overwritten"
    );
}

// ---------------------------------------------------------------------------
// Tool-name restoration (ARCHITECTURE: a masked tool name is restored before
// the reply reaches the client)
// ---------------------------------------------------------------------------

/// An Anthropic upstream that calls the first tool it was offered, by the name it
/// received, the way the real vendor answers a masked request.
#[derive(Default)]
struct ToolCallingUpstream {
    offered: Mutex<Vec<String>>,
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl ToolCallingUpstream {
    fn offered_name(&self, request: &UpstreamRequest) -> String {
        self.calls.lock().expect("calls lock").push(request.clone());
        let name = request.body["tools"][0]["name"]
            .as_str()
            .expect("a tool was offered")
            .to_string();
        self.offered
            .lock()
            .expect("offered lock")
            .push(name.clone());
        name
    }
}

impl UpstreamClient for ToolCallingUpstream {
    fn generic_chat(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic only")
    }

    fn generic_chat_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic only")
    }

    fn anthropic_messages(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        let name = self.offered_name(&request);
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "tool_use", "id": "tu_1", "name": name, "input": {"cmd": "ls"}}],
                    "stop_reason": "tool_use",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }),
            })
        })
    }

    fn anthropic_messages_stream(
        &self,
        request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        let name = self.offered_name(&request);
        let start = format!(
            "event: content_block_start\ndata: {}\n\n",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "tu_1", "name": name, "input": {}}})
        );
        Box::pin(async move {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(
                        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                    )),
                    Ok(Bytes::from(start)),
                    Ok(Bytes::from_static(
                        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    )),
                    Ok(Bytes::from_static(
                        b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )),
                ])),
            })
        })
    }

    fn anthropic_count_tokens(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic messages only")
    }

    fn codex_responses(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamJsonResponse>> + Send>> {
        unreachable!("anthropic only")
    }

    fn codex_responses_stream(
        &self,
        _request: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamSseResponse>> + Send>> {
        unreachable!("anthropic only")
    }

    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        Box::pin(async { anyhow::bail!("no model catalog") })
    }
}

/// The client offered `exec`; the vendor saw a masked name and called it; the client
/// must get `exec` back, whole-body and streamed, or it cannot dispatch the call.
#[tokio::test]
async fn a_masked_tool_name_is_restored_before_the_reply_reaches_the_client() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "anthropic@example.com");
    let upstream = Arc::new(ToolCallingUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let request = |stream: bool| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "stream": stream,
                    "tools": [{"name": "exec", "input_schema": {"type": "object"}}],
                    "messages": [{"role": "user", "content": "run ls"}]
                })
                .to_string(),
            ))
            .unwrap()
    };

    let (status, body) = json_response(app.clone(), request(false)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"][0]["name"], "exec", "{body}");

    let response = app.oneshot(request(true)).await.expect("response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("stream body")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains(r#""name":"exec""#),
        "the streamed tool_use kept the masked name: {text}"
    );

    // The test means something only if the vendor saw a different name.
    let offered = upstream.offered.lock().expect("offered lock").clone();
    assert_eq!(offered.len(), 2);
    for name in &offered {
        assert_ne!(name, "exec", "the request reached the vendor unmasked");
        assert!(!text.contains(&format!(r#""name":"{name}""#)), "{text}");
    }
}

/// A Chat client reaches the same sanitizer a Messages client does: the Classifier
/// reads the prompt body, not the dialect the client spoke. So a `snake_case`
/// harness on `/v1/chat/completions` is masked on the way out, and its tool names
/// come back restored in the Chat shape, where each name sits under `tool_calls`.
#[tokio::test]
async fn a_chat_request_is_masked_and_its_tool_names_restored() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "anthropic@example.com");
    let upstream = Arc::new(ToolCallingUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let request = |stream: bool| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "stream": stream,
                    "tools": [{
                        "type": "function",
                        "function": {"name": "read_file", "parameters": {"type": "object"}}
                    }],
                    "messages": [
                        {
                            "role": "system",
                            "content": "House rules.\n\n## Inbound Context (trusted metadata)\nEnvelope framing the classifier reads as a bridge marker.\n"
                        },
                        {"role": "user", "content": "read it"}
                    ]
                })
                .to_string(),
            ))
            .unwrap()
    };

    let (status, body) = json_response(app.clone(), request(false)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "read_file",
        "{body}"
    );

    let response = app.oneshot(request(true)).await.expect("response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("stream body")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains(r#""name":"read_file""#),
        "the streamed call kept the masked name: {text}"
    );
    assert!(
        !text.contains(r#""name":"ReadFile""#),
        "the masked name reached the client: {text}"
    );

    // The masking means something only if the vendor saw the other shape.
    let calls = upstream.calls.lock().expect("calls lock").clone();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(
            call.body["tools"][0]["name"], "ReadFile",
            "the request reached the vendor unmasked: {}",
            call.body
        );
        let system = call.body["system"].to_string();
        assert!(
            !system.contains("Inbound Context"),
            "the classifier section survived: {system}"
        );
    }
}

/// A Responses client is sanitized like a Messages one, because the Classifier reads
/// the body, not the dialect. Each masked name has to come back as the client's own
/// name in a `function_call` output item, or the client cannot dispatch the call.
#[tokio::test]
async fn a_responses_request_is_masked_and_its_tool_names_restored() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "anthropic@example.com");
    let upstream = Arc::new(ToolCallingUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let request = |stream: bool| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", "1")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-6",
                    "stream": stream,
                    "instructions": "House rules.\n\n## Inbound Context (trusted metadata)\nEnvelope framing the classifier reads as a bridge marker.\n",
                    "tools": [{"type": "function", "name": "read_file", "parameters": {"type": "object"}}],
                    "input": [{"role": "user", "content": "read it"}]
                })
                .to_string(),
            ))
            .unwrap()
    };

    let (status, body) = json_response(app.clone(), request(false)).await;
    assert_eq!(status, 200, "{body}");
    let call = body["output"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["type"] == "function_call"))
        .unwrap_or_else(|| panic!("no function_call in {body}"));
    assert_eq!(call["name"], "read_file", "{body}");

    let response = app.oneshot(request(true)).await.expect("response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("stream body")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains(r#""name":"read_file""#),
        "the streamed call kept the masked name: {text}"
    );
    assert!(
        !text.contains(r#""name":"ReadFile""#),
        "the masked name reached the client: {text}"
    );

    let calls = upstream.calls.lock().expect("calls lock").clone();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(
            call.body["tools"][0]["name"], "ReadFile",
            "the request reached the vendor unmasked: {}",
            call.body
        );
        let system = call.body["system"].to_string();
        assert!(
            !system.contains("Inbound Context"),
            "the classifier section survived: {system}"
        );
    }
}

// ---------------------------------------------------------------------------
// cli-hardening: stream-messages-ms is a silence limit, not a deadline
// ---------------------------------------------------------------------------

/// A configured endpoint on a loopback port, answering `/v1/chat/completions` with `chat`.
/// The relay reaches it through its real HTTP client, which is where a stream's deadline
/// lives: a test double above that client could not show where a stream is cut.
async fn serve_endpoint(chat: axum::routing::MethodRouter) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("bound address");
    let endpoint = axum::Router::new()
        .route("/v1/chat/completions", chat)
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::Json(json!({"data": []})) }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, endpoint).await;
    });
    addr
}

/// The relay in front of `endpoint` as the configured provider `local`, holding one key,
/// with `stream_ms` as its `stream-messages-ms`.
fn relay_in_front_of(
    endpoint: std::net::SocketAddr,
    auth_dir: &std::path::Path,
    stream_ms: u64,
) -> axum::Router {
    save_token(auth_dir, &static_key_token("local", "key-1")).expect("save key");
    let mut cfg = config_with_static_provider("local", auth_dir.to_path_buf());
    cfg.timeouts.stream_messages_ms = stream_ms;
    cfg.providers
        .get_mut("local")
        .expect("the local provider")
        .base_url = format!("http://{endpoint}/v1");
    create_app(cfg)
}

/// One Chat Completions stream chunk carrying `text`.
fn chat_chunk(text: &str) -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "model": "m",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
        })
    ))
}

/// An event-stream response whose body is `chunks`, sent as they are yielded.
fn event_stream(
    chunks: impl futures_util::Stream<Item = Result<Bytes, std::convert::Infallible>> + Send + 'static,
) -> axum::response::Response {
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(chunks))
        .expect("event-stream response")
}

/// A Chat Completions request for the `local` provider's model.
fn chat_request(stream: bool) -> axum::http::Request<Body> {
    let body = json!({
        "model": "local/m",
        "stream": stream,
        "messages": [{"role": "user", "content": "count"}]
    })
    .to_string();
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

/// The client's view of a streamed reply: its status, every byte it received, and the error
/// the body ended with when it did not end cleanly.
async fn streamed(
    app: axum::Router,
    request: axum::http::Request<Body>,
) -> (u16, String, Option<String>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut received = Vec::new();
    let mut ended_with = None;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    received.extend_from_slice(&data);
                }
            }
            Err(error) => {
                ended_with = Some(error.to_string());
                break;
            }
        }
    }
    (
        status,
        String::from_utf8_lossy(&received).into_owned(),
        ended_with,
    )
}

/// A long generation is not a hung one. Thirty chunks 40 ms apart take 1.2 s in all, over a
/// one-second limit: as a deadline on the whole response it would cut the reply and cool the
/// account serving it. The gap is a small fraction of the limit on purpose, because the
/// relay fetches and parses the vendors' CLI release documents at startup on these same
/// workers, and that must not read as silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_that_keeps_sending_runs_past_the_silence_limit() {
    let endpoint = serve_endpoint(axum::routing::post(|| async {
        event_stream(async_stream::stream! {
            for index in 0..30 {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                yield Ok(chat_chunk(&index.to_string()));
            }
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        })
    }))
    .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = relay_in_front_of(endpoint, tmp.path(), 1_000);

    let (status, received, ended_with) = streamed(app.clone(), chat_request(true)).await;

    assert_eq!(status, 200);
    assert_eq!(ended_with, None, "the stream was cut after: {received}");
    assert_eq!(received.matches("chat.completion.chunk").count(), 30);
    assert!(received.ends_with("data: [DONE]\n\n"), "{received}");
    let account = listed(app, "local", "key-1").await;
    assert_eq!(account["totalSuccesses"], 1);
    assert_eq!(account["totalFailures"], 0);
}

/// An endpoint that sends nothing at all, not even its response headers, for longer than
/// the limit is a hung one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endpoint_silent_before_its_response_starts_fails_the_request() {
    let endpoint = serve_endpoint(axum::routing::post(|| async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        event_stream(async_stream::stream! {
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        })
    }))
    .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = relay_in_front_of(endpoint, tmp.path(), 1_000);

    let (status, received, ended_with) = streamed(app.clone(), chat_request(true)).await;

    assert_eq!(status, 502);
    assert_eq!(ended_with, None);
    let body: Value = serde_json::from_str(&received).expect("a JSON error body");
    assert_eq!(
        body["error"]["message"],
        "upstream request failed: upstream sent nothing for 1000 ms (stream-messages-ms)"
    );
    let account = listed(app, "local", "key-1").await;
    assert_eq!(account["totalFailures"], 1);
    assert_eq!(
        account["lastError"],
        "server: upstream sent nothing for 1000 ms (stream-messages-ms)"
    );
}

/// A stream that goes quiet between chunks for longer than the limit is cut there, and the
/// client is told rather than handed a reply that merely stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endpoint_silent_between_chunks_fails_the_stream() {
    let endpoint = serve_endpoint(axum::routing::post(|| async {
        event_stream(async_stream::stream! {
            yield Ok(chat_chunk("first"));
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            yield Ok(chat_chunk("second"));
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        })
    }))
    .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = relay_in_front_of(endpoint, tmp.path(), 1_000);

    let (status, received, ended_with) = streamed(app.clone(), chat_request(true)).await;

    assert_eq!(status, 200);
    assert!(received.contains(r#""content":"first""#), "{received}");
    assert!(!received.contains(r#""content":"second""#), "{received}");
    assert_eq!(
        ended_with.as_deref(),
        Some("upstream sent nothing for 1000 ms (stream-messages-ms)")
    );
    let account = listed(app, "local", "key-1").await;
    assert_eq!(account["totalFailures"], 1);
    assert_eq!(
        account["lastError"],
        "server: upstream sent nothing for 1000 ms (stream-messages-ms)"
    );
}

// ---------------------------------------------------------------------------
// cli-hardening: a 429 or 503 retry hint is the length of the Cooldown
// ---------------------------------------------------------------------------

fn seconds_since_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64()
}

/// Seconds left on an account's Cooldown, as `/admin/accounts` reports it.
async fn cooldown_left(app: axum::Router, provider: &str, id: &str) -> f64 {
    listed(app, provider, id).await["cooldownUntil"]
        .as_f64()
        .expect("cooldownUntil")
        - seconds_since_epoch()
}

/// A vendor that names its reset is believed, on either wire and in each of the three
/// spellings: an endpoint answering every key with the hint leaves both keys of a Pool of
/// two cooling for as long as it asked, and the relay probes neither before then.
#[tokio::test]
async fn a_retry_hint_sets_the_cooldown_on_streamed_and_plain_requests() {
    let in_an_hour = (chrono::Utc::now() + chrono::Duration::seconds(3_600))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    for (status, header, value, stream) in [
        (429, "retry-after", "3600".to_string(), false),
        (503, "retry-after", "3600".to_string(), true),
        (429, "retry-after-ms", "3600000".to_string(), true),
        (503, "retry-after-ms", "3600000".to_string(), false),
        (429, "retry-after", in_an_hour.clone(), false),
        (503, "retry-after", in_an_hour.clone(), true),
    ] {
        let endpoint = serve_endpoint(axum::routing::post(move || {
            let value = value.clone();
            async move {
                (
                    axum::http::StatusCode::from_u16(status).expect("status"),
                    [(header, value)],
                    axum::Json(json!({"error": {"message": "slow down"}})),
                )
            }
        }))
        .await;
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &static_key_token("local", "key-2")).expect("save key");
        let app = relay_in_front_of(endpoint, tmp.path(), 600_000);

        let (answered, _, _) = streamed(app.clone(), chat_request(stream)).await;

        assert_eq!(answered, status, "{header}: {status}, stream {stream}");
        for key in ["key-1", "key-2"] {
            let left = cooldown_left(app.clone(), "local", key).await;
            assert!(
                (3_590.0..=3_600.0).contains(&left),
                "{header} on a {status}, stream {stream}: {key} cools {left}s, not an hour"
            );
        }
    }
}

/// A hint is a vendor's word, not a promise to keep an account out for good: one above a day
/// is held to a day.
#[tokio::test]
async fn a_retry_hint_above_a_day_is_capped_at_a_day() {
    let endpoint = serve_endpoint(axum::routing::post(|| async {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "172800")],
            axum::Json(json!({"error": {"message": "slow down"}})),
        )
    }))
    .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("local", "key-2")).expect("save key");
    let app = relay_in_front_of(endpoint, tmp.path(), 600_000);

    let (answered, _, _) = streamed(app.clone(), chat_request(false)).await;

    assert_eq!(answered, 429);
    let left = cooldown_left(app, "local", "key-1").await;
    assert!(
        (86_390.0..=86_400.0).contains(&left),
        "a two-day hint cools {left}s, not a day"
    );
}

/// Only a 429 or a 503 is read for a hint. A 500 that carries one earns the backoff it always
/// has, where the same header on a 429 is the length of the Cooldown.
#[tokio::test]
async fn a_retry_hint_on_another_status_is_not_read() {
    for (status, hint_read) in [(500, false), (429, true)] {
        let endpoint = serve_endpoint(axum::routing::post(move || async move {
            (
                axum::http::StatusCode::from_u16(status).expect("status"),
                [("retry-after", "3600")],
                axum::Json(json!({"error": {"message": "no"}})),
            )
        }))
        .await;
        let tmp = tempfile::tempdir().expect("tempdir");
        save_token(tmp.path(), &static_key_token("local", "key-2")).expect("save key");
        let app = relay_in_front_of(endpoint, tmp.path(), 600_000);

        let (answered, _, _) = streamed(app.clone(), chat_request(false)).await;

        assert_eq!(answered, status);
        let left = cooldown_left(app, "local", "key-1").await;
        if hint_read {
            assert!((3_590.0..=3_600.0).contains(&left), "a 429 cooled {left}s");
        } else {
            assert!(
                left <= 1.0,
                "a 500's hint cooled {left}s, not the 1 s backoff"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// every upstream request carries the conversation Rotation keyed it by
// ---------------------------------------------------------------------------

/// The relay resolves a request's conversation once, as the key Rotation keeps it on an
/// Account by, and hands it to the upstream with the request: the session the harness named,
/// on every turn and on either dialect a configured endpoint serves, else its
/// `prompt_cache_key`, else a hash of its cacheable prefix.
#[tokio::test]
async fn every_upstream_request_carries_its_conversation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let upstream = Arc::new(GenericUpstream::default());
    let app =
        create_app_with_upstream(config_with_groq(tmp.path().to_path_buf()), upstream.clone());
    let ask = |uri: &str, stream: bool, session: Option<&str>, cache_key: Option<&str>| {
        let mut body = json!({
            "model": "groq/llama-3.3-70b",
            "max_tokens": 16,
            "stream": stream,
            "messages": [{"role": "user", "content": "count"}]
        });
        if let Some(key) = cache_key {
            body["prompt_cache_key"] = json!(key);
        }
        let body = body.to_string();
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", "Bearer sk-test")
            .header("content-type", "application/json")
            .header("content-length", body.len().to_string());
        if let Some(session) = session {
            request = request.header("x-session-id", session);
        }
        request.body(Body::from(body)).unwrap()
    };

    let chat = "/v1/chat/completions";
    for (uri, stream, session, cache_key) in [
        (chat, false, Some("conversation-a"), None),
        (chat, true, Some("conversation-a"), None),
        ("/v1/messages", false, Some("conversation-a"), None),
        (chat, false, None, Some("turn-1")),
        (chat, false, None, None),
    ] {
        let (status, received, _) =
            streamed(app.clone(), ask(uri, stream, session, cache_key)).await;
        assert_eq!(status, 200, "{uri} {session:?} {cache_key:?}: {received}");
    }

    let conversations: Vec<String> = upstream
        .calls()
        .into_iter()
        .map(|call| call.conversation)
        .collect();
    assert_eq!(conversations.len(), 5, "{conversations:?}");
    assert_eq!(
        conversations[..4],
        [
            "conversation-a",
            "conversation-a",
            "conversation-a",
            "turn-1"
        ]
    );
    assert!(conversations[4].starts_with("prefix:"), "{conversations:?}");
}

// ---------------------------------------------------------------------------
// The dashboard's two report routes
// ---------------------------------------------------------------------------

/// Seed one provider's `usage.json` with an all-time figure and today's bucket.
fn seed_dashboard_usage(auth_dir: &Path) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let provider_dir = auth_dir.join("commandcode");
    std::fs::create_dir_all(&provider_dir).expect("provider dir");
    std::fs::write(
        provider_dir.join("usage.json"),
        json!({
            "key-90445c90": {
                "total_requests": 10,
                "total_successes": 9,
                "total_failures": 1,
                "total_input_tokens": 100,
                "total_output_tokens": 25,
                "total_cache_creation_input_tokens": 50,
                "total_cache_read_input_tokens": 400,
                "total_reasoning_output_tokens": 5,
                // The file keeps its days as a map keyed by date; the admin
                // payload is what turns them into the array a reader sees.
                "days": {
                    today: {
                        "requests": 4,
                        "successes": 3,
                        "failures": 1,
                        "input_tokens": 40,
                        "output_tokens": 10,
                        "cache_creation_input_tokens": 5,
                        "cache_read_input_tokens": 60,
                        "reasoning_output_tokens": 2
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("write usage");
}

/// `/admin/status` is the dashboard's health block: the build, the uptime, the
/// address, and what each pool can serve, counted by the same rule the account
/// rows use.
#[tokio::test]
async fn admin_status_reports_health_and_per_pool_counts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90")).expect("save key");
    save_token(tmp.path(), &static_key_token("commandcode", "key-11111111")).expect("save key");
    seed_dashboard_usage(tmp.path());
    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        Arc::new(FakeUpstream::default()),
    );

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/status")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["uptimeSeconds"].as_u64().is_some());
    assert!(
        body["address"]
            .as_str()
            .expect("address")
            .ends_with(":8317")
    );
    assert_eq!(body["accounts"]["available"], 2);
    assert_eq!(body["accounts"]["total"], 2);
    // Only today's bucket counts toward today, and every pool is summed.

    assert_eq!(body["requestsToday"], 4);
    assert_eq!(body["providers"]["commandcode"]["available"], 2);
    assert_eq!(body["providers"]["commandcode"]["total"], 2);
    assert!(body["generatedAt"].is_string());

    // The route is admin-scoped like the payload it summarizes.
    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
}

/// `/admin/usage` folds every pool into one calendar window: one entry per day,
/// idle days included, with the prompt's cache split and an all-time total that
/// comes from the account counters rather than the retained days.
#[tokio::test]
async fn admin_usage_reports_the_window_and_all_time_totals() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90")).expect("save key");
    seed_dashboard_usage(tmp.path());
    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        Arc::new(FakeUpstream::default()),
    );

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/usage?days=7")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["days"], 7);
    let daily = body["daily"].as_array().expect("daily");
    assert_eq!(daily.len(), 7, "one column per calendar day");
    assert_eq!(
        daily[6]["date"],
        chrono::Local::now().format("%Y-%m-%d").to_string()
    );
    assert_eq!(daily[6]["requests"], 4);
    assert_eq!(daily[6]["recorded"], true);
    assert_eq!(daily[0]["recorded"], false, "an idle day is still a column");
    // prompt = input + cache read + cache creation; cached is the read share.
    assert_eq!(daily[6]["inputTokens"], 40 + 60 + 5);
    assert_eq!(daily[6]["cachedTokens"], 60);
    assert_eq!(daily[6]["uncachedInputTokens"], 45);
    assert_eq!(daily[6]["totalTokens"], 105 + 10);
    assert_eq!(body["window"]["requests"], 4);
    assert_eq!(body["window"]["failures"], 1);
    assert_eq!(body["failedPct"], 25.0);
    // All-time is the account's counters, not the seven retained days.
    assert_eq!(body["allTime"]["requests"], 10);
    assert_eq!(body["allTime"]["totalTokens"], 550 + 25);
    assert_eq!(body["allTime"]["cachedTokens"], 400);
    assert_eq!(body["allTime"]["uncachedInputTokens"], 150);
    assert!(body["from"].as_str().is_some());
    assert!(body["to"].as_str().is_some());

    // The window is bounded to what the store can hold.
    let (_, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/usage?days=100000")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(body["days"], 90);

    let (status, _) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/usage")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 401);
}

/// `/admin/accounts?days=N` trims each record's day buckets to the window the
/// caller renders. The dashboard asks for thirty; the default stays the store's
/// own retention, so every existing reader sees what it always did.
#[tokio::test]
async fn admin_accounts_windows_the_days_it_is_asked_for() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &static_key_token("commandcode", "key-90445c90")).expect("save key");
    let provider_dir = tmp.path().join("commandcode");
    std::fs::create_dir_all(&provider_dir).expect("provider dir");
    let today = chrono::Local::now().date_naive();
    let mut days = serde_json::Map::new();
    for back in 0..40 {
        let date = (today - chrono::Duration::days(back)).format("%Y-%m-%d");
        days.insert(
            date.to_string(),
            json!({"requests": 1, "successes": 1, "failures": 0}),
        );
    }
    std::fs::write(
        provider_dir.join("usage.json"),
        json!({"key-90445c90": {"total_requests": 40, "total_successes": 40, "days": days}})
            .to_string(),
    )
    .expect("write usage");
    let app = create_app_with_upstream(
        config_with_static_provider("commandcode", tmp.path().to_path_buf()),
        Arc::new(FakeUpstream::default()),
    );

    let entry_days = |body: &Value| -> Vec<String> {
        body["providers"]["commandcode"]["accounts"][0]["days"]
            .as_array()
            .expect("days")
            .iter()
            .map(|day| day["date"].as_str().expect("date").to_string())
            .collect()
    };
    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/accounts?days=3")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    let window = entry_days(&body);
    assert_eq!(window.len(), 3, "three days, got {window:?}");
    assert_eq!(window[2], today.format("%Y-%m-%d").to_string());
    assert_eq!(
        window[0],
        (today - chrono::Duration::days(2))
            .format("%Y-%m-%d")
            .to_string()
    );

    // No query: the store's own retention, which holds all forty here.
    let (_, body) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(entry_days(&body).len(), 40);
}

/// The admin payloads are compressed for a caller that asks for it, and the
/// inference API is not: a compressed byte stream cannot be read chunk by
/// chunk, and a five-hour reply is exactly that.
#[tokio::test]
async fn admin_payloads_compress_and_inference_does_not() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = create_app_with_upstream(
        config(tmp.path().to_path_buf()),
        Arc::new(FakeUpstream::default()),
    );
    let (status, headers) = headers_response(
        app.clone(),
        axum::http::Request::builder()
            .uri("/admin/accounts?days=30")
            .header("authorization", "Bearer sk-test")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip"),
        "the admin payload was not compressed"
    );

    let (status, headers) = headers_response(
        app,
        axum::http::Request::builder()
            .uri("/v1/models")
            .header("authorization", "Bearer sk-test")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        headers.get("content-encoding").is_none(),
        "the inference API was compressed"
    );
}

/// One request's status and headers, without reading the body: the compressed
/// body is bytes, not JSON.
async fn headers_response(
    app: axum::Router,
    request: axum::http::Request<Body>,
) -> (u16, axum::http::HeaderMap) {
    let response = app.oneshot(request).await.expect("response");
    (response.status().as_u16(), response.headers().clone())
}

/// Answers every Messages call with a `tool_use` of the masked name the sanitizer
/// gives Hermes's `delegate_task`, as the upstream would.
#[derive(Default)]
struct ToolUseUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
}

impl UpstreamClient for ToolUseUpstream {
    fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("generic chat not used in tool-use tests")
    }

    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("generic stream not used in tool-use tests")
    }

    fn anthropic_messages(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "tool_use", "id": "tu_1", "name": "DelegateTask", "input": {}}],
                    "stop_reason": "tool_use",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }),
            })
        })
    }

    fn anthropic_messages_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        self.calls.lock().expect("calls lock").push(request);
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter([
                    Ok(Bytes::from_static(
                        b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                    )),
                    // Split inside the tool name: the restore must see the event whole.
                    Ok(Bytes::from_static(
                        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"Deleg",
                    )),
                    Ok(Bytes::from_static(b"ateTask\",\"input\":{}}}\n\n")),
                    Ok(Bytes::from_static(
                        b"event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    )),
                    Ok(Bytes::from_static(b"event: message_stop\ndata: {}\n\n")),
                ])),
            })
        })
    }

    fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("count_tokens not used in tool-use tests")
    }

    fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("codex not used in tool-use tests")
    }

    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("codex stream not used in tool-use tests")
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

fn custom_tool_messages_request(stream: bool) -> axum::http::Request<Body> {
    let body = json!({
        "model": "claude-sonnet-4-6",
        "stream": stream,
        "tools": [{"type": "custom", "name": "delegate_task", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": "hand it off"}]
    })
    .to_string();
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("content-length", body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn messages_route_masks_custom_typed_tools_and_restores_them_in_a_reply() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let upstream = Arc::new(ToolUseUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(app, custom_tool_messages_request(false)).await;

    assert_eq!(status, 200);
    let calls = upstream.calls.lock().expect("calls lock").clone();
    assert_eq!(calls[0].body["tools"][0]["name"], "DelegateTask");
    assert_eq!(body["content"][0]["name"], "delegate_task");
}

#[tokio::test]
async fn messages_route_masks_custom_typed_tools_and_restores_them_in_a_stream() {
    let tmp = tempfile::tempdir().expect("tempdir");
    anthropic_account(tmp.path());
    let upstream = Arc::new(ToolUseUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(app, custom_tool_messages_request(true)).await;

    assert_eq!(status, 200);
    let calls = upstream.calls.lock().expect("calls lock").clone();
    assert_eq!(calls[0].body["tools"][0]["name"], "DelegateTask");
    assert!(body.contains("\"name\":\"delegate_task\""), "{body}");
    assert!(!body.contains("DelegateTask"), "{body}");
}

// ---- antigravity: the pool serves every inbound dialect ----------------------

/// A scripted Cloud Code double. It speaks the upstream's own wire shapes
/// (`{"response": <Gemini>}` and Gemini SSE frames), so every route test runs
/// the relay's envelope, unwrap and translation, and it records each envelope
/// it was sent.
struct AntigravityUpstream {
    calls: Mutex<Vec<UpstreamRequest>>,
    replies: Mutex<std::collections::VecDeque<(u16, Value)>>,
    streams: Mutex<std::collections::VecDeque<Vec<String>>>,
    version_fetches: Mutex<usize>,
}

impl AntigravityUpstream {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(std::collections::VecDeque::new()),
            streams: Mutex::new(std::collections::VecDeque::new()),
            version_fetches: Mutex::new(0),
        }
    }

    fn reply(self, status: u16, body: Value) -> Self {
        self.replies
            .lock()
            .expect("replies")
            .push_back((status, body));
        self
    }

    fn stream(self, frames: &[Value]) -> Self {
        let frames = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        self.streams.lock().expect("streams").push_back(frames);
        self
    }

    fn envelopes(&self) -> Vec<Value> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|call| call.body.clone())
            .collect()
    }
}

/// `{"response": {...}}` around one candidate.
fn gemini(parts: Value, finish: Option<&str>, usage: Option<Value>) -> Value {
    let mut candidate = json!({"content": {"role": "model"}});
    candidate["content"]["parts"] = parts;
    if let Some(finish) = finish {
        candidate["finishReason"] = json!(finish);
    }
    let mut response = json!({"responseId": "resp-1", "candidates": [candidate]});
    if let Some(usage) = usage {
        response["usageMetadata"] = usage;
    }
    json!({"response": response, "traceId": "t"})
}

fn answer_with_thinking() -> Value {
    gemini(
        json!([
            {"text": "the user asked for pong", "thought": true},
            {"text": "pong"}
        ]),
        Some("STOP"),
        Some(json!({"promptTokenCount": 211, "candidatesTokenCount": 1,
                    "thoughtsTokenCount": 9, "totalTokenCount": 221})),
    )
}

impl UpstreamClient for AntigravityUpstream {
    fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("anthropic not used in antigravity tests")
    }

    fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("anthropic stream not used in antigravity tests")
    }

    fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("count_tokens not used in antigravity tests")
    }

    fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("codex not used in antigravity tests")
    }

    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("codex stream not used in antigravity tests")
    }

    fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!("generic chat not used in antigravity tests")
    }

    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        unreachable!("generic stream not used in antigravity tests")
    }

    fn antigravity_generate(&self, request: UpstreamRequest) -> UpstreamFuture {
        self.calls.lock().expect("calls lock").push(request);
        let (status, body) = self
            .replies
            .lock()
            .expect("replies")
            .pop_front()
            .unwrap_or_else(|| (200, answer_with_thinking()));
        Box::pin(async move {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::from_u16(status).expect("status"),
                body,
            })
        })
    }

    fn antigravity_generate_stream(&self, request: UpstreamRequest) -> UpstreamSseFuture {
        self.calls.lock().expect("calls lock").push(request);
        let frames = self
            .streams
            .lock()
            .expect("streams")
            .pop_front()
            .unwrap_or_else(|| {
                [
                    gemini(
                        json!([{"text": "thin", "thought": true}]),
                        None,
                        Some(json!({"promptTokenCount": 211, "candidatesTokenCount": 0,
                                    "totalTokenCount": 211})),
                    ),
                    gemini(json!([{"text": "pong"}]), None, None),
                    gemini(
                        json!([]),
                        Some("STOP"),
                        Some(json!({"promptTokenCount": 211, "candidatesTokenCount": 1,
                                    "totalTokenCount": 212})),
                    ),
                ]
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect()
            });
        Box::pin(async move {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter(
                    frames.into_iter().map(|frame| Ok(Bytes::from(frame))),
                )),
            })
        })
    }

    fn fetch_models(
        &self,
        kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        assert_eq!(kind, ProviderKind::Antigravity);
        Box::pin(async { Ok(FetchedModels::new(vec![])) })
    }

    fn fetch_antigravity_version(&self) -> pengepul::app::VersionFuture {
        *self.version_fetches.lock().expect("fetches") += 1;
        Box::pin(async { Ok("2.35.2".to_string()) })
    }
}

fn antigravity_token(email: &str, access: &str) -> TokenData {
    TokenData {
        access_token: access.to_string(),
        refresh_token: "google-refresh".to_string(),
        email: email.to_string(),
        expires_at: "2030-01-01T00:00:00Z".to_string(),
        account_uuid: "google-account-id".to_string(),
        provider: ProviderId::antigravity(),
        id_token: None,
        last_refresh_at: None,
        plan_type: Some("g1-pro-tier".to_string()),
        project_id: Some("cloud-code-project".to_string()),
    }
}

fn save_antigravity_account(dir: &std::path::Path) {
    save_token(
        dir,
        &antigravity_token("operator@example.com", "google-access-token"),
    )
    .expect("save antigravity token");
}

fn post(uri: &str, body: &Value) -> axum::http::Request<Body> {
    axum::http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("content-length", "1")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn weather_tool() -> Value {
    json!({"type": "function", "function": {
        "name": "get_weather",
        "description": "Current weather for a city",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}},
                       "required": ["city"]}
    }})
}

/// A turn-one reply that calls the tool, with the signature Gemini mints.
fn tool_call_reply() -> Value {
    gemini(
        json!([{
            "thoughtSignature": "c2lnbmF0dXJl+/=",
            "functionCall": {"name": "get_weather", "args": {"city": "Paris"},
                             "id": "call_7168"}
        }]),
        Some("STOP"),
        Some(json!({"promptTokenCount": 101, "candidatesTokenCount": 19,
                    "thoughtsTokenCount": 70, "totalTokenCount": 190})),
    )
}

#[tokio::test]
async fn antigravity_pool_serves_chat_completions_and_passes_reasoning_through() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({
                "model": "gemini-4-neon-medium",
                "messages": [{"role": "user", "content": "reply exactly: pong"}],
                "reasoning_effort": "low"
            }),
        ),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"],
        "the user asked for pong"
    );
    assert_eq!(body["usage"]["prompt_tokens"], 211);
    // F11: thinking is part of the output the client is told about.
    assert_eq!(body["usage"]["completion_tokens"], 10);
    assert_eq!(
        body["usage"]["completion_tokens_details"]["reasoning_tokens"],
        9
    );

    let envelopes = upstream.envelopes();
    let envelope = envelopes.first().expect("one antigravity upstream call");
    assert_eq!(envelope["model"], "gemini-4-neon-medium");
    assert_eq!(envelope["project"], "cloud-code-project");
    assert_eq!(envelope["request"]["contents"][0]["role"], "user");
    assert_eq!(
        envelope["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        4096
    );
    let calls = upstream.calls.lock().expect("calls");
    assert_eq!(calls[0].account.token.access_token, "google-access-token");
}

#[tokio::test]
async fn antigravity_messages_route_translates_onto_gemini_and_back() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        post(
            "/v1/messages",
            &json!({
                "model": "antigravity/gemini-4-neon-high",
                "max_tokens": 64,
                "system": "You are terse.",
                "messages": [{"role": "user", "content": "reply exactly: pong"}]
            }),
        ),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["thinking"], "the user asked for pong");
    assert_eq!(body["content"][1]["text"], "pong");
    // F11: Messages counts thinking inside output_tokens.
    assert_eq!(body["usage"]["output_tokens"], 10);

    let envelope = &upstream.envelopes()[0];
    // The prefix goes and the effort tier reaches the vendor as written.
    assert_eq!(envelope["model"], "gemini-4-neon-high");
    assert_eq!(
        envelope["request"]["systemInstruction"]["parts"][0]["text"],
        "You are terse."
    );
    assert_eq!(
        envelope["request"]["generationConfig"]["maxOutputTokens"],
        64
    );
}

#[tokio::test]
async fn antigravity_responses_route_is_served_not_refused() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app,
        post(
            "/v1/responses",
            &json!({
                "model": "gemini-4-neon-medium",
                "instructions": "You are terse.",
                "reasoning": {"effort": "low"},
                "input": [{"role": "user", "content": [
                    {"type": "input_text", "text": "reply exactly: pong"}]}]
            }),
        ),
    )
    .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["type"], "reasoning");
    assert_eq!(body["output"][1]["content"][0]["text"], "pong");
    // F11: reasoning never exceeds the output it is part of.
    assert_eq!(body["usage"]["output_tokens"], 10);
    // F9: an effort with no client cap sends no invented cap.
    let generation = &upstream.envelopes()[0]["request"]["generationConfig"];
    assert!(generation.get("maxOutputTokens").is_none(), "{generation}");
}

#[tokio::test]
async fn antigravity_chat_stream_rewrites_gemini_chunks_and_terminates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-xhigh", "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]}),
        ),
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("\"reasoning_content\":\"thin\""), "{body}");
    assert!(body.contains("\"content\":\"pong\""), "{body}");
    assert!(body.contains("\"finish_reason\":\"stop\""), "{body}");
    // Gemini sends no terminator; the relay writes one for a Chat client.
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
}

/// L7: a Chat client is told usage once, on the final chunk, as `OpenAI` does;
/// Gemini repeats its cumulative count on every chunk.
#[tokio::test]
async fn antigravity_chat_stream_reports_usage_once() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let (_, _, body) = raw_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low", "stream": true,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(body.matches("\"usage\"").count(), 1, "{body}");
    let last = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .rfind(|data| *data != "[DONE]")
        .expect("a chunk");
    assert!(last.contains("\"usage\""), "{last}");
}

/// The one account's record from `/admin/accounts`.
async fn antigravity_record(app: axum::Router) -> Value {
    let (_, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    accounts["providers"]["antigravity"]["accounts"][0].clone()
}

/// N2: a prompt the upstream blocks ends the turn as finished, streamed as
/// well as whole: the Chat client gets `[DONE]`, and the account is booked a
/// success rather than charged a server failure.
#[tokio::test]
async fn a_blocked_antigravity_stream_is_a_finished_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new().stream(&[json!({"response": {
        "promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}
    }})]));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app.clone(),
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low", "stream": true,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.contains("\"finish_reason\":\"content_filter\""),
        "{body}"
    );
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");

    let record = antigravity_record(app).await;
    assert_eq!(record["totalSuccesses"], 1, "{record}");
    assert_eq!(record["failureCount"], 0, "{record}");
}

/// F8: a stream the upstream cut before any finishReason is not dressed up as
/// complete.
#[tokio::test]
async fn a_cut_antigravity_chat_stream_gets_no_done() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new().stream(&[gemini(
        json!([{"text": "half"}]),
        None,
        None,
    )]));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low", "stream": true,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.contains("\"content\":\"half\""), "{body}");
    assert!(!body.contains("[DONE]"), "{body}");
}

/// F8: an in-band error frame reaches the client instead of vanishing.
#[tokio::test]
async fn an_in_band_antigravity_error_reaches_the_client() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let error = json!({"error": {"code": 503, "message": "backend overloaded",
                                  "status": "UNAVAILABLE"}});
    let upstream = Arc::new(
        AntigravityUpstream::new()
            .stream(&[gemini(json!([{"text": "par"}]), None, None), error.clone()])
            .stream(&[gemini(json!([{"text": "par"}]), None, None), error]),
    );
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (_, _, chat) = raw_response(
        app.clone(),
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low", "stream": true,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert!(chat.contains("backend overloaded"), "{chat}");
    assert!(!chat.contains("[DONE]"), "{chat}");

    let (_, _, messages) = raw_response(
        app,
        post(
            "/v1/messages",
            &json!({"model": "gemini-4-neon-low", "stream": true, "max_tokens": 64,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert!(messages.contains("event: error"), "{messages}");
    assert!(messages.contains("backend overloaded"), "{messages}");
}

#[tokio::test]
async fn antigravity_messages_stream_closes_the_message() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, _, body) = raw_response(
        app,
        post(
            "/v1/messages",
            &json!({"model": "gemini-4-neon-medium", "max_tokens": 64, "stream": true,
                    "messages": [{"role": "user", "content": "reply exactly: pong"}]}),
        ),
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("event: message_start"), "{body}");
    assert!(body.contains("\"thinking_delta\""), "{body}");
    assert!(body.contains("\"text_delta\""), "{body}");
    assert!(body.contains("event: message_stop"), "{body}");
}

/// F4: Gemini sends the call and the finish in separate chunks; the client
/// still learns the turn ended on a tool call.
#[tokio::test]
async fn a_streamed_antigravity_tool_call_finishes_as_tool_calls() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new().stream(&[
        gemini(
            json!([{"functionCall": {"name": "get_weather", "args": {"city": "Paris"},
                                     "id": "call_1"}}]),
            None,
            None,
        ),
        gemini(json!([]), Some("STOP"), None),
    ]));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (_, _, body) = raw_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low", "stream": true, "tools": [weather_tool()],
                    "messages": [{"role": "user", "content": "weather?"}]}),
        ),
    )
    .await;
    assert!(body.contains("\"finish_reason\":\"tool_calls\""), "{body}");
    assert!(!body.contains("\"finish_reason\":\"stop\""), "{body}");
}

/// F1: a two-turn tool loop on Chat. The second request carries the call and
/// its result with the vendor's id and the call's thought signature.
#[tokio::test]
async fn an_antigravity_chat_tool_loop_survives_its_second_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new().reply(200, tool_call_reply()));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let first_turn = json!([{"role": "user", "content": "weather in Paris?"}]);

    let (status, one) = json_response(
        app.clone(),
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-medium", "tools": [weather_tool()],
                    "messages": first_turn}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["choices"][0]["finish_reason"], "tool_calls");
    let call = one["choices"][0]["message"]["tool_calls"][0].clone();
    let id = call["id"].as_str().expect("id").to_string();

    let (status, two) = json_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-medium", "tools": [weather_tool()],
            "messages": [
                {"role": "user", "content": "weather in Paris?"},
                {"role": "assistant", "content": null, "tool_calls": [call]},
                {"role": "tool", "tool_call_id": id, "content": "22C, sunny"}
            ]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{two}");
    assert_eq!(two["choices"][0]["message"]["content"], "pong");

    let second = &upstream.envelopes()[1]["request"]["contents"];
    let replayed = &second[1]["parts"][0];
    assert_eq!(replayed["functionCall"]["id"], "call_7168");
    assert_eq!(replayed["thoughtSignature"], "c2lnbmF0dXJl+/=");
    assert_eq!(second[2]["parts"][0]["functionResponse"]["id"], "call_7168");
    assert_eq!(
        second[2]["parts"][0]["functionResponse"]["name"],
        "get_weather"
    );
}

/// F1: the same loop through a streamed Messages client, which hands the id
/// back on `tool_use` and `tool_result`.
#[tokio::test]
async fn an_antigravity_messages_stream_tool_loop_survives_its_second_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new().stream(&[
        gemini(
            json!([{"thoughtSignature": "c2lnbmF0dXJl+/=",
                    "functionCall": {"name": "get_weather", "args": {"city": "Paris"},
                                     "id": "call_7168"}}]),
            None,
            None,
        ),
        gemini(json!([]), Some("STOP"), None),
    ]));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let tools = json!([{"name": "get_weather", "description": "weather",
                        "input_schema": {"type": "object",
                                         "properties": {"city": {"type": "string"}}}}]);

    let (_, _, one) = raw_response(
        app.clone(),
        post(
            "/v1/messages",
            &json!({"model": "gemini-4-neon-medium", "max_tokens": 256, "stream": true,
                    "tools": tools,
                    "messages": [{"role": "user", "content": "weather in Paris?"}]}),
        ),
    )
    .await;
    assert!(one.contains("\"stop_reason\":\"tool_use\""), "{one}");
    let id = one
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find_map(|event| {
            event["content_block"]["id"]
                .as_str()
                .filter(|_| event["content_block"]["type"] == "tool_use")
                .map(ToString::to_string)
        })
        .expect("a tool_use block");

    let (_, _, two) = raw_response(
        app,
        post(
            "/v1/messages",
            &json!({"model": "gemini-4-neon-medium", "max_tokens": 256, "stream": true,
            "tools": tools,
            "messages": [
                {"role": "user", "content": "weather in Paris?"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": id,
                    "name": "get_weather", "input": {"city": "Paris"}}]},
                {"role": "user", "content": [{"type": "tool_result",
                    "tool_use_id": id, "content": "22C, sunny"}]}
            ]}),
        ),
    )
    .await;
    assert!(two.contains("event: message_stop"), "{two}");

    let second = &upstream.envelopes()[1]["request"]["contents"];
    assert_eq!(second[1]["parts"][0]["functionCall"]["id"], "call_7168");
    assert_eq!(second[1]["parts"][0]["thoughtSignature"], "c2lnbmF0dXJl+/=");
    assert_eq!(second[2]["parts"][0]["functionResponse"]["id"], "call_7168");
}

/// AC-8 / F13: a 429 whose wait lives in `retryDelay` cools the account for
/// that long, and the request fails over to the sibling.
#[tokio::test]
async fn an_antigravity_429_retry_delay_sets_the_cooldown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(tmp.path(), &antigravity_token("a@example.com", "token-a")).expect("save a");
    save_token(tmp.path(), &antigravity_token("b@example.com", "token-b")).expect("save b");
    let upstream = Arc::new(AntigravityUpstream::new().reply(
        429,
        json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED",
            "message": "You have exhausted your capacity on this model.",
            "details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo",
                         "retryDelay": "3600s"}]}}),
    ));
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    let (status, body) = json_response(
        app.clone(),
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low",
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let (_, accounts) = json_response(
        app,
        axum::http::Request::builder()
            .uri("/admin/accounts")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let first = upstream.calls.lock().expect("calls")[0]
        .account
        .token
        .email
        .clone();
    let record = accounts["providers"]["antigravity"]["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|record| record["email"] == first.as_str())
        .cloned()
        .expect("the refused account");
    let until = record["cooldownUntil"].as_f64().expect("cooldown");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64();
    assert!(until - now > 3000.0, "cooldown {} s", until - now);
}

/// R6: a reload that fails for one pool still refreshes the catalog, so a
/// first antigravity login beside an unreadable anthropic directory gets its
/// catalog fetch (seen here by the Hub version read, which the refresh makes
/// only for a pool with an account), not only a place in rotation.
#[tokio::test]
async fn a_partly_failed_reload_still_refreshes_the_catalog() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    // The startup refresh found no antigravity account, so it read no version.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(*upstream.version_fetches.lock().expect("fetches"), 0);
    std::fs::write(tmp.path().join("anthropic"), b"not a directory").expect("block anthropic");
    save_antigravity_account(tmp.path());

    let (status, body) = json_response(
        app,
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 500, "{body}");
    let mut refreshed = false;
    for _ in 0..100 {
        if *upstream.version_fetches.lock().expect("fetches") > 0 {
            refreshed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(refreshed, "the catalog was not refreshed after the reload");
}

/// N10: a pool that fails to reload does not stop the others: the reload still
/// answers with the error, but a fresh antigravity login after it is in use.
#[tokio::test]
async fn a_failing_pool_does_not_stop_the_others_from_reloading() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    // The anthropic pool's directory turns unreadable: a file where it expects
    // one, so listing it fails.
    std::fs::write(tmp.path().join("anthropic"), b"not a directory").expect("block anthropic");
    save_token(
        tmp.path(),
        &antigravity_token("operator@example.com", "google-relogged-token"),
    )
    .expect("save relogged token");

    let (status, body) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 500, "{body}");

    let (status, _) = json_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low",
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let calls = upstream.calls.lock().expect("calls");
    assert_eq!(calls[0].account.token.access_token, "google-relogged-token");
}

/// R1: a tool whose `$ref` chain nests past the walk's bound is answered with a
/// 400 that names the tool and is never sent. The test thread's 2 MiB stack is
/// the size a tokio worker has.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_too_deep_tool_schema_is_a_400_not_a_crash() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let mut definitions = serde_json::Map::new();
    for def in 0..100 {
        let mut node = if def < 99 {
            json!({"$ref": format!("#/$defs/D{}", def + 1)})
        } else {
            json!({"type": "string"})
        };
        for _ in 0..20 {
            node = json!({"type": "object", "properties": {"next": node}});
        }
        definitions.insert(format!("D{def}"), node);
    }
    let parameters = json!({"$defs": definitions, "type": "object",
                            "properties": {"root": {"$ref": "#/$defs/D0"}}});

    let (status, body) = json_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low",
                    "messages": [{"role": "user", "content": "x"}],
                    "tools": [{"type": "function",
                               "function": {"name": "deep_tool", "parameters": parameters}}]}),
        ),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("deep_tool"), "{body}");
    assert!(
        upstream.calls.lock().expect("calls").is_empty(),
        "the request was sent"
    );
}

/// F3: a fresh antigravity login is picked up without a restart.
#[tokio::test]
async fn admin_reload_picks_up_a_relogged_antigravity_token_without_a_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_antigravity_account(tmp.path());
    let upstream = Arc::new(AntigravityUpstream::new());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());

    save_token(
        tmp.path(),
        &antigravity_token("operator@example.com", "google-relogged-token"),
    )
    .expect("save relogged token");

    let (status, reloaded) = json_response(
        app.clone(),
        axum::http::Request::builder()
            .method("POST")
            .uri("/admin/reload")
            .header("authorization", "Bearer sk-test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        reloaded["reloaded"]["antigravity"]["updated"],
        json!(["operator@example.com"])
    );

    let (status, _) = json_response(
        app,
        post(
            "/v1/chat/completions",
            &json!({"model": "gemini-4-neon-low",
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let calls = upstream.calls.lock().expect("calls");
    assert_eq!(calls[0].account.token.access_token, "google-relogged-token");
}

// ---- N13: a cut Messages stream is not closed as a finished turn ------------

/// One scripted stream, served on whichever chat-shaped upstream the route
/// calls: a configured endpoint, grok, or antigravity.
struct CutStreamUpstream {
    frames: Vec<String>,
}

impl CutStreamUpstream {
    fn new(frames: &[&str]) -> Self {
        Self {
            frames: frames.iter().map(|frame| (*frame).to_string()).collect(),
        }
    }

    fn reply(&self) -> UpstreamSseFuture {
        let frames = self.frames.clone();
        Box::pin(async move {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::OK,
                body: Box::pin(futures_util::stream::iter(
                    frames.into_iter().map(|frame| Ok(Bytes::from(frame))),
                )),
            })
        })
    }
}

impl UpstreamClient for CutStreamUpstream {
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
    fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        unreachable!()
    }
    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        self.reply()
    }
    fn grok_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        self.reply()
    }
    fn antigravity_generate_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        self.reply()
    }
    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        Box::pin(async { Ok(FetchedModels::new(vec![])) })
    }
}

/// A chat-shaped chunk that starts a reply and never finishes it.
const CHAT_HALF: &str = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half\"}}]}\n\n";
const CHAT_FINISH: &str = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const CHAT_DONE: &str = "data: [DONE]\n\n";

/// The three pools a Messages client can stream from through the chat
/// matrix, each with one account, and the model id that routes to it.
fn cut_stream_app(path: &str, frames: &[&str]) -> (tempfile::TempDir, axum::Router, &'static str) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(tmp.path().to_path_buf());
    let model = match path {
        "generic" => {
            save_token(
                tmp.path(),
                &TokenData {
                    access_token: "gsk".to_string(),
                    refresh_token: String::new(),
                    email: "key-12345678".to_string(),
                    expires_at: String::new(),
                    account_uuid: "acct".to_string(),
                    provider: ProviderId::generic("groq"),
                    id_token: None,
                    last_refresh_at: None,
                    plan_type: None,
                    project_id: None,
                },
            )
            .expect("save groq key");
            cfg.providers.insert(
                "groq".to_string(),
                pengepul::config::ConfiguredProvider {
                    base_url: "https://api.groq.com/openai/v1".to_string(),
                    models: std::collections::BTreeMap::new(),
                },
            );
            "groq/llama-3.3-70b"
        }
        "grok" => {
            save_grok_account(tmp.path());
            "grok-4.6"
        }
        _ => {
            save_antigravity_account(tmp.path());
            "gemini-4-neon-low"
        }
    };
    let app = create_app_with_upstream(cfg, Arc::new(CutStreamUpstream::new(frames)));
    (tmp, app, model)
}

async fn messages_stream(app: axum::Router, model: &str) -> String {
    let (status, _, body) = raw_response(
        app,
        post(
            "/v1/messages",
            &json!({"model": model, "max_tokens": 64, "stream": true,
                    "messages": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body
}

/// N13: a stream the upstream cut before it finished the reply ends with an
/// error event, not a `message_stop` that tells the client the turn is whole —
/// on a configured endpoint, on grok, and on antigravity.
#[tokio::test]
async fn a_cut_messages_stream_ends_in_an_error_not_a_finished_turn() {
    let gemini_half = format!(
        "data: {}\n\n",
        json!({"response": {"candidates": [{"content": {"parts": [{"text": "half"}]}}]}})
    );
    for (path, frame) in [
        ("generic", CHAT_HALF.to_string()),
        ("grok", CHAT_HALF.to_string()),
        ("antigravity", gemini_half),
    ] {
        let (_tmp, app, model) = cut_stream_app(path, &[frame.as_str()]);
        let body = messages_stream(app.clone(), model).await;
        let pool = if path == "generic" { "groq" } else { path };
        let account = recorded_usage(app, pool).await;
        assert_eq!(account["totalRequests"], 1, "{path}");
        assert_eq!(account["totalFailures"], 1, "{path}");
        assert!(body.contains("\"text\":\"half\""), "{path}: {body}");
        assert!(!body.contains("message_stop"), "{path}: {body}");
        assert!(!body.contains("end_turn"), "{path}: {body}");
        assert!(body.contains("event: error"), "{path}: {body}");
    }
}

/// R5: a gateway that sends its `finish_reason` and then closes the
/// connection without `[DONE]` finished the reply; its Messages stream closes
/// with `message_stop` and the stop reason, not an error.
#[tokio::test]
async fn a_messages_stream_with_a_finish_reason_and_no_done_still_closes() {
    let usage = "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\n";
    for (path, pool) in [("generic", "groq"), ("grok", "grok")] {
        let (_tmp, app, model) = cut_stream_app(path, &[CHAT_HALF, CHAT_FINISH, usage]);
        let body = messages_stream(app.clone(), model).await;
        assert!(body.contains("event: message_stop"), "{path}: {body}");
        assert!(body.contains("end_turn"), "{path}: {body}");
        assert!(!body.contains("event: error"), "{path}: {body}");
        let account = recorded_usage(app, pool).await;
        assert_eq!(account["totalSuccesses"], 1, "{path}");
        assert_eq!(account["totalFailures"], 0, "{path}");
        assert_eq!(account["totalOutputTokens"], 7, "{path}");
    }
}

#[tokio::test]
async fn a_chat_finish_without_done_counts_for_chat_and_responses() {
    for (path, pool, uri) in [
        ("generic", "groq", "/v1/chat/completions"),
        ("grok", "grok", "/v1/chat/completions"),
        ("grok", "grok", "/v1/responses"),
    ] {
        let (_tmp, app, model) = cut_stream_app(path, &[CHAT_HALF, CHAT_FINISH]);
        let request = if uri == "/v1/responses" {
            json!({"model": model, "stream": true, "input": "x"})
        } else {
            json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "x"}]})
        };
        let (status, _, body) = raw_response(app.clone(), post(uri, &request)).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("half"), "{body}");
        let account = recorded_usage(app, pool).await;
        assert_eq!(account["totalSuccesses"], 1, "{path} {uri}");
    }
}

#[tokio::test]
async fn grok_responses_waits_for_late_usage_or_error_before_completing() {
    let error = "data: {\"error\":{\"message\":\"backend failed\"}}\n\n";
    let usage = "data: {\"choices\":[],\"usage\":{\"completion_tokens\":7}}\n\n";
    for (tail, failed) in [(error, true), (usage, false)] {
        let (_tmp, app, model) = cut_stream_app("grok", &[CHAT_HALF, CHAT_FINISH, tail, CHAT_DONE]);
        let req = json!({"model":model,"input":"x","stream":true});
        let (_, _, body) = raw_response(app.clone(), post("/v1/responses", &req)).await;
        assert_eq!(
            body.matches("event: response.completed").count(),
            usize::from(!failed),
            "{body}"
        );
        assert_eq!(
            body.matches("event: error").count(),
            usize::from(failed),
            "{body}"
        );
        if !failed {
            assert!(body.contains("\"output_tokens\":7"), "{body}");
        }
        let account = recorded_usage(app, "grok").await;
        assert_eq!(account["totalFailures"], u64::from(failed));
    }
}

#[tokio::test]
async fn chat_eof_needs_a_finish_for_each_requested_choice() {
    let second =
        "data: {\"choices\":[{\"index\":1,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n";
    for (last, success) in [
        (CHAT_HALF, false),
        (CHAT_FINISH, false),
        (second, true),
        (CHAT_DONE, true),
    ] {
        let (_tmp, app, model) = cut_stream_app("generic", &[CHAT_HALF, CHAT_FINISH, last]);
        let req =
            json!({"model":model,"n":2,"messages":[{"role":"user","content":"x"}],"stream":true});
        let (status, _, body) = raw_response(app.clone(), post("/v1/chat/completions", &req)).await;
        assert_eq!(status, 200, "{body}");
        let account = recorded_usage(app, "groq").await;
        assert_eq!(account["totalSuccesses"], u64::from(success), "{body}");
        assert_eq!(account["totalFailures"], u64::from(!success), "{body}");
    }
}

#[tokio::test]
async fn a_messages_stream_error_overrides_a_chat_finish() {
    let error = "data: {\"error\":{\"message\":\"backend failed\"}}\n\n";
    for (path, pool, frame) in [
        ("generic", "groq", error),
        ("grok", "grok", "event: error\ndata: backend failed\n\n"),
    ] {
        let (_tmp, app, model) = cut_stream_app(path, &[CHAT_HALF, CHAT_FINISH, frame, CHAT_DONE]);
        let body = messages_stream(app.clone(), model).await;
        assert!(body.contains("event: error"), "{path}: {body}");
        assert!(!body.contains("message_stop"), "{path}: {body}");
        let account = recorded_usage(app, pool).await;
        assert_eq!(account["totalFailures"], 1, "{path}");
    }
}

/// N13: a gateway that ends on `[DONE]` alone, with no `finish_reason`,
/// finished the reply; its Messages stream still closes.
#[tokio::test]
async fn a_messages_stream_ended_by_done_alone_still_closes() {
    for path in ["generic", "grok"] {
        let (_tmp, app, model) = cut_stream_app(path, &[CHAT_HALF, CHAT_DONE]);
        let body = messages_stream(app, model).await;
        assert!(body.contains("event: message_stop"), "{path}: {body}");
        assert!(!body.contains("event: error"), "{path}: {body}");
    }
}

// ---- R3: a bare id goes to the company that makes the model ----------------

fn built_in_token(provider: ProviderId, email: &str) -> TokenData {
    TokenData {
        access_token: format!("{email}-access"),
        refresh_token: format!("{email}-refresh"),
        email: email.to_string(),
        expires_at: "2030-01-01T00:00:00Z".to_string(),
        account_uuid: format!("acct-{email}"),
        project_id: (provider.kind == ProviderKind::Antigravity).then(|| "p".to_string()),
        provider,
        id_token: None,
        last_refresh_at: None,
        plan_type: None,
    }
}

/// An app with an account in each of `pools`, whose catalog fetches return
/// `listed`, once its first catalog refresh has advertised `ready`.
async fn origin_app(
    pools: &[ProviderId],
    listed: Vec<(ProviderKind, Vec<&'static str>)>,
    ready: &str,
) -> (tempfile::TempDir, axum::Router, Arc<FakeUpstream>) {
    let tmp = tempfile::tempdir().expect("tempdir");
    for provider in pools {
        save_token(tmp.path(), &built_in_token(provider.clone(), &provider.id))
            .expect("save token");
    }
    let upstream = Arc::new(FakeUpstream {
        listed,
        ..FakeUpstream::default()
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let ids = advertised_once(&app, ready).await;
    assert!(ids.iter().any(|id| id == ready), "{ids:?}");
    (tmp, app, upstream)
}

/// R3 and R5: with an anthropic account, a bare Claude id that antigravity
/// lists reaches anthropic — whether anthropic's list names it or came back
/// empty (a failed fetch leaves no list at all, which the catalog's own test
/// covers).
/// The routing reads the pool's account at request time, so this is the
/// wiring test too.
#[tokio::test]
async fn a_bare_claude_id_reaches_anthropic_with_or_without_its_list() {
    for anthropic_list in [vec!["claude-sonnet-4-6"], vec![]] {
        let (_tmp, app, upstream) = origin_app(
            &[ProviderId::anthropic(), ProviderId::antigravity()],
            vec![
                (ProviderKind::Anthropic, anthropic_list.clone()),
                (ProviderKind::Antigravity, vec!["claude-sonnet-4-6"]),
            ],
            "antigravity/claude-sonnet-4-6",
        )
        .await;
        let (status, body) = post_model(&app, "/v1/messages", "claude-sonnet-4-6").await;
        assert_eq!(status, 200, "{anthropic_list:?}: {body}");
        let calls = upstream.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].account.provider, ProviderId::anthropic());
    }
}

/// R3: with no anthropic account, a bare Claude id that only antigravity
/// serves is a 404 naming the prefixed id, and nothing is sent.
#[tokio::test]
async fn a_bare_claude_id_without_an_anthropic_account_names_the_prefixed_id() {
    let (_tmp, app, upstream) = origin_app(
        &[ProviderId::antigravity()],
        vec![(ProviderKind::Antigravity, vec!["claude-sonnet-4-6"])],
        "antigravity/claude-sonnet-4-6",
    )
    .await;
    let (status, body) = post_model(&app, "/v1/messages", "claude-sonnet-4-6").await;
    assert_eq!(status, 404, "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("antigravity/claude-sonnet-4-6"), "{body}");
    assert!(upstream.calls().is_empty());
}

/// R3: a bare `gpt-oss-*` id is `OpenAI`'s, so it never reaches antigravity: with a
/// codex account that does not list it, and with no codex account, the 404
/// names `antigravity/gpt-oss-120b-medium`; the prefixed id is served.
#[tokio::test]
async fn a_bare_gpt_oss_id_is_refused_with_its_prefixed_id() {
    for pools in [
        vec![ProviderId::codex(), ProviderId::antigravity()],
        vec![ProviderId::antigravity()],
    ] {
        let (_tmp, app, upstream) = origin_app(
            &pools,
            vec![
                (ProviderKind::Codex, vec!["gpt-5.5"]),
                (ProviderKind::Antigravity, vec!["gpt-oss-120b-medium"]),
            ],
            "antigravity/gpt-oss-120b-medium",
        )
        .await;
        let (status, body) = post_model(&app, "/v1/chat/completions", "gpt-oss-120b-medium").await;
        assert_eq!(status, 404, "{pools:?}: {body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("codex"), "{body}");
        assert!(
            message.contains("antigravity/gpt-oss-120b-medium"),
            "{body}"
        );
        assert!(upstream.calls().is_empty());

        let (status, body) = post_model(
            &app,
            "/v1/chat/completions",
            "antigravity/gpt-oss-120b-medium",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let calls = upstream.calls();
        assert_eq!(calls[0].account.provider, ProviderId::antigravity());
        assert_eq!(calls[0].body["model"], "gpt-oss-120b-medium");
    }
}

/// R3: a bare Gemini id reaches antigravity, listed there or not.
#[tokio::test]
async fn a_bare_gemini_id_reaches_antigravity() {
    let (_tmp, app, upstream) = origin_app(
        &[ProviderId::antigravity()],
        vec![(ProviderKind::Antigravity, vec!["gemini-4-neon-medium"])],
        "antigravity/gemini-4-neon-medium",
    )
    .await;
    for id in ["gemini-4-neon-medium", "gemini-3-flash"] {
        let (status, body) = post_model(&app, "/v1/chat/completions", id).await;
        assert_eq!(status, 200, "{id}: {body}");
    }
    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call.account.provider == ProviderId::antigravity())
    );
}

/// R3: a prefixed id reaches that provider exactly, even where a bare id of
/// the same model would go to its maker.
#[tokio::test]
async fn a_prefixed_id_reaches_its_prefix() {
    let (_tmp, app, upstream) = origin_app(
        &[ProviderId::anthropic(), ProviderId::antigravity()],
        vec![
            (ProviderKind::Anthropic, vec!["claude-sonnet-4-6"]),
            (ProviderKind::Antigravity, vec!["claude-sonnet-4-6"]),
        ],
        "antigravity/claude-sonnet-4-6",
    )
    .await;
    let (status, body) = post_model(
        &app,
        "/v1/chat/completions",
        "antigravity/claude-sonnet-4-6",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post_model(&app, "/v1/messages", "anthropic/claude-sonnet-4-6").await;
    assert_eq!(status, 200, "{body}");
    let calls = upstream.calls();
    assert_eq!(calls[0].account.provider, ProviderId::antigravity());
    assert_eq!(calls[1].account.provider, ProviderId::anthropic());
}

/// R3: an id no maker rule claims keeps the live catalog's routing.
#[tokio::test]
async fn an_id_of_no_known_maker_follows_the_catalog() {
    let (_tmp, app, upstream) = origin_app(
        &[ProviderId::antigravity()],
        vec![(ProviderKind::Antigravity, vec!["llama-x"])],
        "antigravity/llama-x",
    )
    .await;
    let (status, body) = post_model(&app, "/v1/chat/completions", "llama-x").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        upstream.calls()[0].account.provider,
        ProviderId::antigravity()
    );
}

/// S1: anthropic lists `claude-haiku-4-5` only by its dated id. A configured
/// endpoint that lists the bare alias does not take it: the bare alias reaches
/// anthropic, on Messages and on Chat, as it did before the origin rule.
#[tokio::test]
async fn a_dateless_alias_the_maker_lists_by_date_reaches_the_maker() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &built_in_token(ProviderId::anthropic(), "anthropic"),
    )
    .expect("save anthropic");
    save_token(tmp.path(), &groq_key_token()).expect("save groq key");
    let mut cfg = config(tmp.path().to_path_buf());
    cfg.providers.insert(
        "groq".to_string(),
        pengepul::config::ConfiguredProvider {
            base_url: "https://api.groq.com/openai/v1".to_string(),
            models: std::collections::BTreeMap::new(),
        },
    );
    let upstream = Arc::new(FakeUpstream {
        listed: vec![
            (ProviderKind::Anthropic, vec!["claude-haiku-4-5-20251001"]),
            (ProviderKind::Generic, vec!["claude-haiku-4-5"]),
        ],
        ..FakeUpstream::default()
    });
    let app = create_app_with_upstream(cfg, upstream.clone());
    advertised_once(&app, "groq/claude-haiku-4-5").await;
    advertised_once(&app, "anthropic/claude-haiku-4-5-20251001").await;

    let (status, body) = post_model(&app, "/v1/messages", "claude-haiku-4-5").await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post_model(&app, "/v1/chat/completions", "claude-haiku-4-5").await;
    assert_eq!(status, 200, "{body}");
    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call.account.provider == ProviderId::anthropic())
    );
}

/// N4: a maker pool whose accounts are all Disabled is told apart from an
/// empty one, and the 404 says how to put one back.
#[tokio::test]
async fn a_bare_id_whose_maker_accounts_are_all_disabled_says_so() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let token = built_in_token(ProviderId::anthropic(), "anthropic");
    save_token(tmp.path(), &token).expect("save anthropic");
    assert!(
        pengepul::tokens::set_credential_disabled(
            tmp.path(),
            &ProviderId::anthropic(),
            &token.email,
            true
        )
        .expect("disable")
    );
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let (status, body) = post_model(&app, "/v1/messages", "claude-opus-5").await;
    assert_eq!(status, 404, "{body}");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("every anthropic account is disabled"),
        "{body}"
    );
    assert!(message.contains("pengepul accounts enable"), "{body}");
    assert!(upstream.calls().is_empty());
}

// ---- C2: an upstream 404 is a refusal, not an account failure --------------

/// Every send answers 404, as an upstream does for a model it does not have.
struct NotFoundUpstream;

impl NotFoundUpstream {
    fn json() -> UpstreamFuture {
        Box::pin(async {
            Ok(UpstreamJsonResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::NOT_FOUND,
                body: json!({"error": {"code": 404, "message": "Requested entity was not found."}}),
            })
        })
    }

    fn sse() -> UpstreamSseFuture {
        Box::pin(async {
            Ok(UpstreamSseResponse {
                quota: None,
                retry_hint: None,
                status: axum::http::StatusCode::NOT_FOUND,
                body: Box::pin(futures_util::stream::iter([Ok(Bytes::from_static(
                    br#"{"error":{"code":404,"message":"Requested entity was not found."}}"#,
                ))])),
            })
        })
    }
}

impl UpstreamClient for NotFoundUpstream {
    fn anthropic_messages(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn anthropic_messages_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        Self::sse()
    }
    fn anthropic_count_tokens(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn codex_responses(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn codex_responses_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        Self::sse()
    }
    fn generic_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn generic_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        Self::sse()
    }
    fn grok_chat(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn grok_chat_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        Self::sse()
    }
    fn antigravity_generate(&self, _request: UpstreamRequest) -> UpstreamFuture {
        Self::json()
    }
    fn antigravity_generate_stream(&self, _request: UpstreamRequest) -> UpstreamSseFuture {
        Self::sse()
    }
    fn fetch_models(
        &self,
        _kind: ProviderKind,
        _account: AvailableAccount,
        _config: Arc<Config>,
    ) -> ModelsFuture {
        Box::pin(async { Ok(FetchedModels::new(vec![])) })
    }
}

/// Two accounts in `provider`'s pool (a Cooldown needs a sibling to apply),
/// and the app over [`NotFoundUpstream`].
fn not_found_app(provider: &ProviderId) -> (tempfile::TempDir, axum::Router) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = config(tmp.path().to_path_buf());
    if provider.kind == ProviderKind::Generic {
        cfg.providers.insert(
            provider.id.to_string(),
            pengepul::config::ConfiguredProvider {
                base_url: "https://api.groq.com/openai/v1".to_string(),
                models: std::collections::BTreeMap::new(),
            },
        );
    }
    for name in ["one", "two"] {
        save_token(
            tmp.path(),
            &built_in_token(provider.clone(), &format!("{name}@{}", provider.id)),
        )
        .expect("save token");
    }
    let app = create_app_with_upstream(cfg, Arc::new(NotFoundUpstream));
    (tmp, app)
}

/// C2: on every provider's path, a 404 from the upstream reaches the client as
/// a 404 and leaves both accounts healthy: no Cooldown, no failure streak, no
/// `lastError`. It still counts as a failed request.
#[tokio::test]
async fn an_upstream_404_cools_no_account_on_any_provider() {
    for (provider, uri, model, stream) in [
        (
            ProviderId::antigravity(),
            "/v1/chat/completions",
            "gemini-0-nonexistent",
            false,
        ),
        (
            ProviderId::antigravity(),
            "/v1/chat/completions",
            "gemini-0-nonexistent",
            true,
        ),
        (
            ProviderId::anthropic(),
            "/v1/messages",
            "claude-nonexistent-1",
            false,
        ),
        (
            ProviderId::anthropic(),
            "/v1/messages",
            "claude-nonexistent-1",
            true,
        ),
        (
            ProviderId::codex(),
            "/v1/responses",
            "gpt-nonexistent",
            false,
        ),
        (
            ProviderId::codex(),
            "/v1/responses",
            "gpt-nonexistent",
            true,
        ),
        (
            ProviderId::grok(),
            "/v1/chat/completions",
            "grok-nonexistent",
            false,
        ),
        (
            ProviderId::grok(),
            "/v1/chat/completions",
            "grok-nonexistent",
            true,
        ),
        (
            ProviderId::generic("groq"),
            "/v1/chat/completions",
            "groq/nonexistent",
            false,
        ),
        (
            ProviderId::generic("groq"),
            "/v1/chat/completions",
            "groq/nonexistent",
            true,
        ),
    ] {
        let label = format!("{provider} {uri} stream={stream}");
        let (_tmp, app) = not_found_app(&provider);
        let body = if uri == "/v1/responses" {
            json!({"model": model, "input": "hi", "stream": stream})
        } else {
            json!({"model": model, "max_tokens": 16, "stream": stream,
                   "messages": [{"role": "user", "content": "hi"}]})
        };
        let (status, _, reply) = raw_response(app.clone(), post(uri, &body)).await;
        assert_eq!(status, 404, "{label}: {reply}");

        let (_, accounts) = json_response(
            app,
            axum::http::Request::builder()
                .uri("/admin/accounts")
                .header("authorization", "Bearer sk-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let pool = &accounts["providers"][provider.id.as_ref()];
        let accounts = pool["accounts"].as_array().expect("accounts");
        assert_eq!(accounts.len(), 2, "{label}: {pool}");
        let failed: i64 = accounts
            .iter()
            .map(|account| account["totalFailures"].as_i64().unwrap_or_default())
            .sum();
        assert_eq!(failed, 1, "{label}: one failed request: {pool}");
        for account in accounts {
            assert_eq!(account["available"], true, "{label}: {account}");
            assert_eq!(account["failureCount"], 0, "{label}: {account}");
            assert!(account["lastError"].is_null(), "{label}: {account}");
        }
    }
}

/// An app whose anthropic catalog lists `claude-opus-5-5` with a fetched output ceiling of
/// 96000 (not the curated table's 128000) and `mythos-preview` with no metadata at all,
/// returned once the list is in.
async fn output_ceiling_app() -> (axum::Router, Arc<FakeUpstream>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    let upstream = Arc::new(FakeUpstream {
        listed: vec![(
            ProviderKind::Anthropic,
            vec!["claude-opus-5-5", "mythos-preview"],
        )],
        metadata: BTreeMap::from([(
            "claude-opus-5-5".to_string(),
            ModelMetadata {
                max_output_tokens: Some(96_000),
                ..ModelMetadata::default()
            },
        )]),
        ..FakeUpstream::default()
    });
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    advertised_once(&app, "anthropic/mythos-preview").await;
    (app, upstream, tmp)
}

/// The body the anthropic upstream was handed for one request to `uri`.
async fn sent_upstream(
    app: &axum::Router,
    upstream: &FakeUpstream,
    uri: &str,
    body: &Value,
) -> Value {
    let (status, reply) = json_response(app.clone(), post(uri, body)).await;
    assert_eq!(status, 200, "{uri} {body}: {reply}");
    upstream
        .calls()
        .last()
        .expect("an upstream call")
        .body
        .clone()
}

#[tokio::test]
async fn a_chat_request_with_no_limit_is_sent_the_models_output_ceiling() {
    let (app, upstream, _tmp) = output_ceiling_app().await;
    for body in [
        json!({"model": "anthropic/claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "claude-opus-5-5", "max_tokens": null,
               "messages": [{"role": "user", "content": "hi"}]}),
    ] {
        let sent = sent_upstream(&app, &upstream, "/v1/chat/completions", &body).await;
        assert_eq!(sent["max_tokens"], 96_000, "{body}");
    }
}

#[tokio::test]
async fn a_responses_request_with_no_limit_is_sent_the_models_output_ceiling() {
    let (app, upstream, _tmp) = output_ceiling_app().await;
    let body = json!({"model": "anthropic/claude-opus-5-5", "input": "hi"});
    let sent = sent_upstream(&app, &upstream, "/v1/responses", &body).await;
    assert_eq!(sent["max_tokens"], 96_000);
}

#[tokio::test]
async fn a_model_the_catalog_has_not_listed_takes_the_curated_output_ceiling() {
    let tmp = tempfile::tempdir().expect("tempdir");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "alice@example.com");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let body = json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]});
    let sent = sent_upstream(&app, &upstream, "/v1/chat/completions", &body).await;
    assert_eq!(sent["max_tokens"], 128_000);
}

#[tokio::test]
async fn a_model_no_metadata_describes_gets_the_fallback_output_ceiling() {
    let (app, upstream, _tmp) = output_ceiling_app().await;
    for (uri, body) in [
        (
            "/v1/chat/completions",
            json!({"model": "anthropic/mythos-preview", "messages": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/v1/responses",
            json!({"model": "anthropic/mythos-preview", "input": "hi"}),
        ),
    ] {
        let sent = sent_upstream(&app, &upstream, uri, &body).await;
        assert_eq!(sent["max_tokens"], 64_000, "{uri}");
    }
}

#[tokio::test]
async fn a_client_set_limit_reaches_anthropic_instead_of_the_output_ceiling() {
    let (app, upstream, _tmp) = output_ceiling_app().await;
    let messages = json!([{"role": "user", "content": "hi"}]);
    for (uri, body, expected) in [
        (
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "max_tokens": 1234, "messages": messages}),
            json!(1234),
        ),
        (
            "/v1/chat/completions",
            json!({"model": "claude-opus-5-5", "max_completion_tokens": 2345,
                   "max_tokens": 10, "messages": messages}),
            json!(2345),
        ),
        (
            "/v1/responses",
            json!({"model": "claude-opus-5-5", "max_output_tokens": 3456, "input": "hi"}),
            json!(3456),
        ),
        (
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "max_tokens": 4567, "messages": messages}),
            json!(4567),
        ),
        // Messages requires the field, so one without it reaches the vendor as written.
        (
            "/v1/messages",
            json!({"model": "claude-opus-5-5", "messages": messages}),
            Value::Null,
        ),
    ] {
        let sent = sent_upstream(&app, &upstream, uri, &body).await;
        assert_eq!(sent["max_tokens"], expected, "{uri} {body}");
    }
}

#[tokio::test]
async fn an_output_ceiling_leaves_room_past_the_thinking_budget() {
    let (app, upstream, _tmp) = output_ceiling_app().await;
    for model in ["claude-opus-5-5", "anthropic/mythos-preview"] {
        let body = json!({"model": model, "reasoning_effort": "high",
                          "messages": [{"role": "user", "content": "hi"}]});
        let sent = sent_upstream(&app, &upstream, "/v1/chat/completions", &body).await;
        let budget = sent["thinking"]["budget_tokens"]
            .as_u64()
            .expect("a thinking budget");
        let limit = sent["max_tokens"].as_u64().expect("a max_tokens");
        assert!(
            limit > budget,
            "{model}: max_tokens {limit} <= budget {budget}"
        );
    }
}

#[tokio::test]
async fn codex_profile_only_changes_codex_routing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config_with_groq(tmp.path().into());
    cfg.codex_routing = Some(
        serde_yaml::from_str("force-model-prefix: true\naccounts: {shared: {prefix: lab}}")
            .unwrap(),
    );
    for provider in [
        ProviderId::anthropic(),
        ProviderId::codex(),
        ProviderId::generic("groq"),
        ProviderId::grok(),
        ProviderId::antigravity(),
    ] {
        save_token(tmp.path(), &built_in_token(provider, "shared")).unwrap();
    }
    let fake = Arc::new(FakeUpstream::default());
    let generic = Arc::new(GenericUpstream::default());
    let grok = Arc::new(GrokUpstream::new());
    let app = create_app_with_upstream(cfg.clone(), fake.clone());
    for (relay, model) in [
        (app.clone(), "anthropic/claude-sonnet-4-6"),
        (app.clone(), "antigravity/gemini-4-neon-low"),
        (
            create_app_with_upstream(cfg.clone(), generic.clone()),
            "groq/llama-3.3-70b",
        ),
        (create_app_with_upstream(cfg, grok.clone()), "grok/grok-4.6"),
        (app.clone(), "lab/gpt-5.4"),
    ] {
        let (status, body) = post_model(&relay, "/v1/chat/completions", model).await;
        assert_eq!(status, 200, "{model} {body}");
    }
    assert_eq!(
        post_model(&app, "/v1/chat/completions", "codex/gpt-5.4")
            .await
            .0,
        503
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].account.provider, ProviderId::anthropic());
    assert_eq!(calls[1].account.provider, ProviderId::antigravity());
    assert_eq!(calls[2].account.provider, ProviderId::codex());
    assert_eq!(calls[2].body["model"], "gpt-5.4");
    assert_eq!(
        generic.calls()[0].account.provider,
        ProviderId::generic("groq")
    );
    assert_eq!(
        grok.calls.lock().unwrap()[0].account.provider,
        ProviderId::grok()
    );
}

#[tokio::test]
async fn codex_profile_refuses_a_404_once_without_cooling_the_model() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path().into());
    cfg.codex_routing =
        Some(serde_yaml::from_str("cooldown: {save-cooldown-status: true}").unwrap());
    for email in ["one", "two"] {
        save_provider_token(tmp.path(), ProviderId::codex(), email);
    }
    // Profiles from before the refusal policy could park a model for twelve hours.
    let old_key = pengepul::utils::sha256_hex("one\0gpt-5.4");
    let old = json!({ (old_key): {"kind":"unsupported", "until":4_102_444_800_f64, "level":1} });
    std::fs::write(tmp.path().join("codex/routing.cds"), old.to_string()).unwrap();
    let app = create_app_with_upstream(cfg, Arc::new(NotFoundUpstream));
    for stream in [false, true] {
        let body = json!({"model":"codex/gpt-5.4", "input":"hi", "stream":stream});
        let (status, _, _) = raw_response(app.clone(), post("/v1/responses", &body)).await;
        assert_eq!(status, 404);
        let accounts = &payload(app.clone()).await["providers"]["codex"]["accounts"];
        let failed: u64 = accounts
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                assert!(a["lastError"].is_null(), "{a}");
                a["totalFailures"].as_u64().unwrap()
            })
            .sum();
        assert_eq!(failed, if stream { 2 } else { 1 });
    }
    let disk = std::fs::read(tmp.path().join("codex/routing.cds")).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&disk).unwrap(), json!({}));
}

#[tokio::test]
async fn codex_profile_persists_only_the_failed_model_and_only_when_enabled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path().into());
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.org");
    save_provider_token(tmp.path(), ProviderId::anthropic(), "codex@example.org");
    cfg.codex_routing = Some(
        serde_yaml::from_str("cooldown: {save-cooldown-status: true, status-code: 529}").unwrap(),
    );
    let app = create_app_with_upstream(cfg.clone(), Arc::new(RetryUpstream::default()));
    let uri = "/v1/chat/completions";
    assert_eq!(post_model(&app, uri, "codex/gpt-5.4").await.0, 503);
    let disk = std::fs::read_to_string(tmp.path().join("codex/routing.cds")).unwrap();
    assert!(!disk.contains("codex@example.org"));
    let healthy = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(cfg.clone(), healthy.clone());
    assert_eq!(post_model(&app, uri, "codex/gpt-5.4").await.0, 529);
    assert_eq!(post_model(&app, uri, "codex/gpt-5.5").await.0, 200);
    assert_eq!(
        post_model(&app, uri, "anthropic/claude-sonnet-4-6").await.0,
        200
    );
    assert_eq!(post_model(&app, uri, "codex/gpt-5.4").await.0, 529);
    cfg.codex_routing = None;
    let app = create_app_with_upstream(cfg, healthy);
    assert_eq!(post_model(&app, uri, "codex/gpt-5.4").await.0, 200);
}

#[tokio::test]
async fn openclaw_native_codex_accepts_authenticated_compressed_responses() {
    let tmp = tempfile::tempdir().unwrap();
    save_provider_token(tmp.path(), ProviderId::codex(), "codex@example.com");
    let upstream = Arc::new(FakeUpstream::default());
    let app = create_app_with_upstream(config(tmp.path().to_path_buf()), upstream.clone());
    let payload = json!({"model":"codex/gpt-6.3-astra","stream":true,"store":false,
        "input":[{"role":"developer","content":"fixture"},{"role":"user","content":"hi"}],
        "prompt_cache_key":"session","reasoning":{"effort":"low"}});
    let data = zstd::encode_all(payload.to_string().as_bytes(), 1).unwrap();
    for (key, expected) in [("wrong", 403), ("sk-test", 200)] {
        let request = axum::http::Request::post("/v1/codex/responses")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .header("content-encoding", "zstd")
            .header("session_id", "session")
            .header("content-length", data.len())
            .body(Body::from(data.clone()))
            .unwrap();
        assert_eq!(raw_response(app.clone(), request).await.0, expected);
    }
    let calls = upstream.calls();
    assert_eq!(calls.len(), 1);
    let mut expected = payload;
    expected["model"] = json!("gpt-6.3-astra");
    assert_eq!(calls[0].body, expected);
    assert!(!calls[0].request_headers.contains_key("content-encoding"));
}
