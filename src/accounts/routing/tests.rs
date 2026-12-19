use super::*;
use serde_json::json;

fn route(id: &str) -> Route {
    Route::new(
        "astra",
        None,
        &HeaderMap::new(),
        &json!({"prompt_cache_key":id}),
    )
}
fn router(settings: &str) -> Router {
    Router::new(serde_yaml::from_str(settings).unwrap())
}
fn pick(r: &mut Router, q: &Route, t: f64) -> String {
    r.choose(
        q,
        &mut Plan::default(),
        &[candidate("a"), candidate("b")],
        t,
    )
    .unwrap()
    .0
}
fn candidate(email: &'static str) -> Candidate<'static> {
    Candidate {
        email,
        until: 0.,
        failure: None,
    }
}
#[test]
fn smooth_weights_priority_and_prefix() {
    let mut r =
        router("strategy: weighted-round-robin\naccounts: {a: {weight: 3}, b: {weight: 1}}");
    let q = route("");
    assert_eq!((0..40).filter(|_| pick(&mut r, &q, 0.) == "a").count(), 30);
    let mut r = router("force-model-prefix: true\naccounts: {b: {priority: 9, prefix: lab}}");
    assert_eq!(pick(&mut r, &q, 0.), "a");
    assert_eq!(
        pick(
            &mut r,
            &Route {
                prefix: Some("lab".into()),
                ..q
            },
            1.
        ),
        "b"
    );
}
#[test]
fn ttl_parent_and_guardian() {
    let mut r = router("session-affinity: true\nsession-affinity-ttl: 1m5s");
    assert_eq!(pick(&mut r, &route("parent"), 0.), "a");
    let child = Route::new(
        "astra",
        None,
        &HeaderMap::new(),
        &json!({"parent_session_id":"parent","prompt_cache_key":"child"}),
    );
    assert_eq!(pick(&mut r, &child, 60.), "a");
    let guard = Route {
        model: "other".into(),
        guardian: true,
        ..child
    };
    assert_eq!(pick(&mut r, &guard, 61.), "a");
    assert_eq!(pick(&mut r, &route("parent"), 66.), "b");
}
#[test]
fn compaction_and_nested_prefix() {
    let mut r = router("session-affinity: true");
    for input in [
        json!(["a", "b", "c"]),
        json!(["a", "b", "c", "d"]),
        json!(["summary", "c", "d", "e"]),
    ] {
        let q = Route::new("astra", None, &HeaderMap::new(), &json!({"input":input}));
        assert_eq!(pick(&mut r, &q, 0.), "a");
    }
}
#[test]
fn transient_rebinding() {
    for (policy, failover, recovered) in [
        ("any", Some("b"), "b"),
        ("quota", Some("b"), "a"),
        ("never", None, "a"),
    ] {
        let mut r = router(&format!(
            "session-affinity: true\nsession-affinity-rebind-on: {policy}"
        ));
        let q = route("s");
        assert_eq!(pick(&mut r, &q, 0.), "a");
        let pool = [
            Candidate {
                email: "a",
                until: 30.,
                failure: Some("server".into()),
            },
            candidate("b"),
        ];
        let selection = r.choose(&q, &mut Plan::default(), &pool, 1.).map(|s| s.0);
        assert_eq!(selection.as_deref(), failover);
        assert_eq!(pick(&mut r, &q, 31.), recovered);
    }
}

#[test]
fn retry_limits_cooldowns_and_model_override() {
    let mut r = router(
        "retry: {request-retry: 1, max-retry-credentials: 1, max-retry-interval: 10}\naccounts: {a: {request-retry: 0}}",
    );
    let mut p = Plan::default();
    let q = route("s");
    let mut pool = [candidate("a"), candidate("b")];
    assert_eq!(r.next(&q, &mut p, &pool, 0.).unwrap().unwrap().0, "a");
    p.retry(503);
    pool[1].until = 9.;
    assert_eq!(r.next(&q, &mut p, &pool, 0.), Err(Duration::from_secs(9)));
    assert_eq!(r.next(&q, &mut p, &pool, 9.).unwrap().unwrap().0, "b");
    assert!(r.next(&q, &mut p, &pool, 9.).unwrap().is_none());
    let mut r = router(
        "session-affinity: true\nsession-affinity-rebind-on-models: ['ASTRA(high)']\ncooldown: {transient-error-cooldown-seconds: -1}\naccounts: {a: {disable-cooling: true}}",
    );
    assert_eq!(r.cooldown("a", "auth"), Some(0.));
    assert_eq!(r.cooldown("b", "server"), Some(0.));
    assert_eq!(pick(&mut r, &q, 10.), "a");
    pool[0].until = 30.;
    assert!(r.choose(&q, &mut Plan::default(), &pool, 12.).is_none());
}

#[test]
fn metadata_distinguishes_children_and_respects_inheritance_switch() {
    let mut h = HeaderMap::new();
    h.insert(
        "x-codex-turn-metadata",
        r#"{"session_id":"p","thread_id":"c"}"#.parse().unwrap(),
    );
    let child = Route::new("astra", None, &h, &json!({}));
    assert_eq!(child.id, Some(hash("c")));
    assert_eq!(child.parent, Some(hash("p")));
    let mut r = router("session-affinity: true\nsession-affinity-subagents: false");
    assert_eq!(pick(&mut r, &route("p"), 0.), "a");
    assert_eq!(pick(&mut r, &child, 1.), "b");
    assert_eq!(pick(&mut r, &route("p"), 2.), "a");
}

#[test]
fn weighted_sticky_turns_consume_credit_and_priority_recovers() {
    let mut r = router("strategy: weighted-round-robin\nsession-affinity: true");
    for _ in 0..3 {
        assert_eq!(pick(&mut r, &route("parent"), 0.), "a");
    }
    for id in ["b1", "b2", "b3"] {
        assert_eq!(pick(&mut r, &route(id), 1.), "b");
    }
    let mut r =
        router("strategy: fill-first\nsession-affinity: true\naccounts: {b: {priority: 1}}");
    let q = route("p");
    let pool = [
        candidate("a"),
        Candidate {
            until: 5.,
            ..candidate("b")
        },
    ];
    assert_eq!(
        r.choose(&q, &mut Plan::default(), &pool, 0.).unwrap().0,
        "a"
    );
    assert_eq!(pick(&mut r, &q, 6.), "a");
    assert_eq!(pick(&mut r, &route("new"), 6.), "b");
}
