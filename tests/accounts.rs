use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pengepul::accounts::{
    AccountManager, RefreshPolicy, RefreshPolicyKind, ToggleError, ToggleOutcome,
};
use pengepul::config::RotationMode;
use pengepul::quota::{QuotaSnapshot, QuotaWindow};
use pengepul::tokens::save_token;
use pengepul::types::{ProviderId, RefreshTokenExhaustedError, TokenData, UsageData};
use serde_json::{Value, json};
use tempfile::tempdir;

#[tokio::test]
async fn since_last_refresh_refreshes_legacy_token_without_last_refresh() {
    let tmp = tempdir().expect("tempdir");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("bob_example_com.json"),
        json!({
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "email": "bob@example.com",
            "type": "codex",
            "expired": "2030-01-01T00:00:00Z",
            "account_uuid": "acct-codex"
        })
        .to_string(),
    )
    .expect("write token");
    let refresh_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&refresh_calls);

    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        move |refresh_token| {
            let captured = Arc::clone(&captured);
            Box::pin(async move {
                captured.lock().unwrap().push(refresh_token);
                Ok(TokenData {
                    access_token: "new-access".to_string(),
                    refresh_token: "new-refresh".to_string(),
                    email: "bob@example.com".to_string(),
                    expires_at: "2030-01-01T00:00:00Z".to_string(),
                    account_uuid: "acct-codex".to_string(),
                    provider: "codex".parse().unwrap(),
                    id_token: None,
                    last_refresh_at: None,
                    plan_type: None,
                    project_id: None,
                })
            })
        },
        RefreshPolicy {
            kind: RefreshPolicyKind::SinceLastRefresh,
            seconds: 8 * 24 * 60 * 60,
        },
    );
    manager.load().expect("load accounts");

    assert!(
        manager
            .refresh_if_due("bob@example.com")
            .await
            .expect("refresh")
    );
    assert_eq!(*refresh_calls.lock().unwrap(), ["old-refresh"]);

    let snapshots = manager.snapshots();
    assert!(snapshots[0]["lastRefreshAt"].is_string());
    assert_eq!(snapshots[0]["email"], "bob@example.com");
}

#[tokio::test]
async fn exhausted_refresh_token_marks_account_for_reauth() {
    let tmp = tempdir().expect("tempdir");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("bob_example_com.json"),
        json!({
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "email": "bob@example.com",
            "type": "codex",
            "expired": "2000-01-01T00:00:00Z",
            "account_uuid": "acct-codex"
        })
        .to_string(),
    )
    .expect("write token");
    add_codex_sibling(tmp.path(), "zed@example.com");
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(async move {
                Err(RefreshTokenExhaustedError::new(
                    "invalid_grant",
                    Some(400),
                    Some("invalid_grant".to_string()),
                )
                .into())
            })
        },
        RefreshPolicy::default(),
    );
    manager.load().expect("load accounts");

    assert!(
        !manager
            .refresh_if_due("bob@example.com")
            .await
            .expect("refresh result")
    );

    let snapshots = manager.snapshots();
    let row = &snapshots[0];
    assert_eq!(row["email"], "bob@example.com");
    assert_eq!(row["available"], false);
    assert_eq!(row["failureCount"], 1);
    assert_eq!(row["totalFailures"], 1);
    assert_eq!(
        row["lastError"],
        "refresh token invalid_grant; re-run login for codex"
    );
}

#[tokio::test]
async fn failure_cooldown_doubles_from_one_second() {
    let tmp = tempdir().expect("tempdir");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("key.json"),
        json!({
            "access_token": "sk-codex",
            "refresh_token": "",
            "email": "codex-abc12345",
            "type": "codex",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write codex token");
    add_codex_sibling(tmp.path(), "zed@example.com");
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| Box::pin(async { anyhow::bail!("unused refresh") }),
        RefreshPolicy::default(),
    );
    manager.load().expect("load accounts");

    // regardless of failure kind, consecutive failures back off 1s, 2s, 4s, …
    for expected in [1.0, 2.0, 4.0] {
        manager.record_failure("codex-abc12345", "auth", Some("Insufficient balance"), None);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64();
        let snapshot = record(&mut manager, "codex-abc12345");
        assert_eq!(snapshot["available"], false);
        let remaining = snapshot["cooldownUntil"].as_f64().expect("cooldownUntil") - now;
        assert!(
            (expected - 0.5..=expected).contains(&remaining),
            "failure expected ~{expected}s cooldown, got {remaining}s"
        );
    }
}

#[tokio::test]
async fn a_credential_that_never_succeeded_is_parked_past_the_transient_error_ceiling() {
    // Five minutes is the ceiling for an account whose error is assumed
    // transient. An account with no success to its name is a different bet: a
    // static key the upstream rejects never recovers on its own, and retrying
    // it every five minutes forever is waste, not availability. Only the
    // ceiling moves -- the 1s, 2s, 4s opening is unchanged, which
    // `failure_cooldown_doubles_from_one_second` pins, and the first success
    // resets the streak and returns the account to Rotation.
    let tmp = tempdir().expect("tempdir");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("key.json"),
        json!({
            "access_token": "sk-codex",
            "refresh_token": "",
            "email": "codex-abc12345",
            "type": "codex",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write codex token");
    add_codex_sibling(tmp.path(), "zed@example.com");
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| Box::pin(async { anyhow::bail!("unused refresh") }),
        RefreshPolicy::default(),
    );
    manager.load().expect("load accounts");

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64()
    };
    let remaining = |manager: &mut AccountManager| {
        record(manager, "codex-abc12345")["cooldownUntil"]
            .as_f64()
            .expect("cooldownUntil")
            - now()
    };

    // 2^12 seconds is past the transient ceiling, so the never-succeeded cap is
    // what the cooldown settles against.
    for _ in 0..13 {
        manager.record_failure("codex-abc12345", "upstream", Some("400"), None);
    }
    let parked = remaining(&mut manager);
    assert!(
        (3_600.0 - 0.5..=3_600.0).contains(&parked),
        "a never-succeeded credential should sit out an hour, got {parked}s"
    );

    // One success proves the credential works, so the account goes back to
    // being treated as good and the five-minute ceiling applies again.
    manager.record_success("codex-abc12345", None, "gpt-5.6");
    for _ in 0..13 {
        manager.record_failure("codex-abc12345", "upstream", Some("400"), None);
    }
    let transient = remaining(&mut manager);
    assert!(
        (300.0 - 0.5..=300.0).contains(&transient),
        "a credential with a success behind it should cap at five minutes, got {transient}s"
    );
}

#[tokio::test]
async fn a_depleted_key_that_never_succeeded_escalates_past_the_flat_billing_cooldown() {
    // The path this pins is `record_billing_cooldown`, not `record_failure`: it is
    // what the failover loop calls when a 400 or 402 body reports exhausted credits
    // (never a 200 — see `record_billing_scoped_failure` in src/app.rs), and
    // unlike its sibling it used to assign a flat ten minutes forever. Measured on
    // the live pool, `key-d792179a` drew 91 requests, served none, and produced
    // exactly that cycle -- 600s at failure_count=1, then 600s again, indefinitely.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("broke@example.com")).expect("save token");
    add_sibling(tmp.path(), "zz-sibling@example.com");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64()
    };
    let remaining = |manager: &mut AccountManager| {
        record(manager, "broke@example.com")["cooldownUntil"]
            .as_f64()
            .expect("cooldownUntil")
            - now()
    };

    // First rejection: the billing base, ten minutes, as before.
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    let first = remaining(&mut manager);
    assert!(
        (600.0 - 0.5..=600.0).contains(&first),
        "the first billing rejection should still sit out ten minutes, got {first}s"
    );

    // A second and third double it, past the flat billing cooldown and up to the
    // never-succeeded ceiling. A credential with no success to its name is not
    // going to clear mid-session, so it should not be probed six times an hour.
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    let second = remaining(&mut manager);
    assert!(
        (1_200.0 - 0.5..=1_200.0).contains(&second),
        "a repeat billing rejection should double the cooldown, got {second}s"
    );
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    let capped = remaining(&mut manager);
    assert!(
        (3_600.0 - 0.5..=3_600.0).contains(&capped),
        "a never-succeeded key should cap at an hour, got {capped}s"
    );

    // And an account that has served something keeps the flat billing cooldown,
    // unchanged: being out of credits is not evidence about the credential.
    manager.record_success("broke@example.com", None, "deepseek-v4.1-flash");
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    manager.record_billing_cooldown("broke@example.com", "insufficient credits");
    let proven = remaining(&mut manager);
    assert!(
        (600.0 - 0.5..=600.0).contains(&proven),
        "an account with a success behind it keeps the flat billing cooldown, got {proven}s"
    );
}

#[tokio::test]
async fn a_billing_rejection_does_not_shorten_a_longer_cooldown() {
    // The guard `record_billing_cooldown` was missing. It used to assign
    // `cooldown_until = now + 600s` unconditionally, so a billing rejection arriving
    // behind a 24-hour reauth cooldown collapsed it to ten minutes and re-selected the
    // account into a failure loop. `record_failure` has always documented "a cooldown
    // only ever grows"; this is the same rule applied to its sibling.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("locked@example.com")).expect("save token");
    add_sibling(tmp.path(), "zz-sibling@example.com");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64()
    };
    let remaining = |manager: &mut AccountManager| {
        record(manager, "locked@example.com")["cooldownUntil"]
            .as_f64()
            .expect("cooldownUntil")
            - now()
    };

    manager.record_refresh_exhausted("locked@example.com", "invalid_grant");
    let locked = remaining(&mut manager);
    assert!(
        (86_400.0 - 0.5..=86_400.0).contains(&locked),
        "the reauth cooldown should be ~24h, got {locked}s"
    );

    manager.record_billing_cooldown("locked@example.com", "insufficient credits");
    let after_billing = remaining(&mut manager);
    assert!(
        after_billing > 3_600.0,
        "a billing rejection collapsed a 24h reauth cooldown to {after_billing}s"
    );
    // And it must not rewrite the reason for a cooldown it did not apply. The billing
    // cooldown was rejected by the guard, so the operator must still be told to re-run
    // login: that field is the tell CONTEXT.md names for a Reauth, and a sibling test
    // (`a_reauth_lockout_is_not_clobbered_by_the_paired_failure`) pins the same rule.
    let snap = record(&mut manager, "locked@example.com");
    let error = snap["lastError"].as_str().unwrap_or_default();
    assert!(
        error.contains("re-run login"),
        "a rejected billing cooldown overwrote the reauth reason: {error:?}"
    );
    assert_eq!(
        snap["failureCount"], 2,
        "the rejection still counts against the account"
    );
}

#[tokio::test]
async fn the_selection_says_whether_affinity_was_honored_or_fell_through() {
    // This value is what the account-selection debug line prints, and without a test
    // on it a regression that always logged `honored` -- or logged the wrong one when
    // an account cooled -- would be invisible to `cargo test`. The log format itself is
    // hand-verified; the decision it reports is not.
    let tmp = tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com"] {
        save_token(tmp.path(), &static_token(email)).expect("save token");
    }
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("reload");

    // First sight of a conversation: Rotation chose, because nothing was recorded yet.
    let first = manager.account_for("conversation-a");
    let chosen = first
        .account
        .as_ref()
        .expect("an account")
        .token
        .email
        .clone();
    assert_eq!(first.affinity.as_str(), "rotation");

    // Second turn, same conversation, account healthy: the preference was honored.
    assert_eq!(
        manager.account_for("conversation-a").affinity.as_str(),
        "honored"
    );

    // Account cooled: the preference exists but could not be honored, and saying
    // `honored` here is exactly the lie that would hide a cache-moving failure.
    manager.record_failure(&chosen, "upstream", Some("503"), None);
    let fallen_through = manager.account_for("conversation-a");
    assert_eq!(fallen_through.affinity.as_str(), "rotation");
}

#[tokio::test]
async fn an_unreadable_usage_file_is_not_overwritten_with_zeros_at_load() {
    // `total_successes` decides a cooldown ceiling now (ADR-0020), so it is a policy
    // input, not only a counter. The permissive-zero load contract (usage-persistence
    // AC-5) is still right for counters, but the *write-back* that follows it would
    // turn a file nobody could read into a permanent "these accounts never succeeded"
    // — the counters regenerate, an hour-long cooldown earned that way does not undo
    // itself. So the load path leaves an unreadable file alone and says so.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    let usage = provider_dir.join("usage.json");
    fs::write(&usage, "{not json").expect("write junk");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load survives corruption");
    // Still permissive: the manager is usable and its counters are zero.
    assert_eq!(manager.snapshots()[0]["totalRequests"], 0);
    // But the unreadable file is untouched, so a later recovery is possible.
    assert_eq!(
        fs::read_to_string(&usage).expect("read"),
        "{not json",
        "load overwrote an unreadable usage file with zeros"
    );

    // Traffic still replaces it, which is the documented permissive contract; this test
    // pins only the load path, and says so rather than implying the file is safe.
    manager.record_success("k@example.com", None, "deepseek-v4.1-flash");
    assert_eq!(
        persisted(&usage)["k@example.com"]["total_requests"],
        1,
        "a served request still writes valid usage"
    );
}

#[tokio::test]
async fn a_lost_usage_file_demotes_until_the_accounts_next_success() {
    // ADR-0020 records that the ceiling reads persisted history, so losing `usage.json`
    // demotes every account and a proven key can be parked for an hour. It also claims
    // the reach of that is bounded. This pins the bound, because the ADR's account of
    // the blast radius rests on it: the ceiling reads `total_successes` in memory, and
    // `record_success` increments that same field, so one served request ends the
    // demotion with no operator action and no restored file.
    //
    // The escalation is what makes this observable: the first billing rejection is
    // always ten minutes, so a single failure distinguishes nothing. A demoted account
    // keeps doubling toward the hour, a proven one stays flat.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("proven@example.com")).expect("save token");
    add_sibling(tmp.path(), "zz-sibling@example.com");
    let usage = tmp.path().join("commandcode").join("usage.json");

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64()
    };
    let remaining = |manager: &mut AccountManager| {
        record(manager, "proven@example.com")["cooldownUntil"]
            .as_f64()
            .expect("cooldownUntil")
            - now()
    };

    // First establish real history: this account has served, so the hour ceiling does
    // not apply to it.
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("proven@example.com", None, "deepseek-v4.1-flash");
    assert!(
        persisted(&usage)["proven@example.com"]["total_successes"]
            .as_i64()
            .expect("total_successes")
            >= 1,
        "the history this test removes has to exist first, or the test proves nothing"
    );

    // The file is lost — an operator tidying up, a fresh host, a bad restore.
    fs::remove_file(&usage).expect("remove usage");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load without history");

    // Demoted: four rejections that would hold a proven account at ten minutes now
    // climb to the hour, because `total_successes` loaded as zero.
    for _ in 0..4 {
        manager.record_billing_cooldown("proven@example.com", "insufficient credits");
    }
    let demoted = remaining(&mut manager);
    assert!(
        (3_600.0 - 0.5..=3_600.0).contains(&demoted),
        "a lost usage file should demote a proven account to the hour ceiling, got {demoted}s"
    );

    // One served request ends it, in this process, with nobody restoring anything.
    manager.record_success("proven@example.com", None, "deepseek-v4.1-flash");
    for _ in 0..4 {
        manager.record_billing_cooldown("proven@example.com", "insufficient credits");
    }
    let recovered = remaining(&mut manager);
    assert!(
        (600.0 - 0.5..=600.0).contains(&recovered),
        "one success should return the account to the flat billing cooldown, got {recovered}s"
    );
}

#[tokio::test]
async fn a_missing_usage_file_is_written_normally_not_treated_as_unreadable() {
    // The guard must not fire for a provider that simply has no history yet, or a first
    // run would never create the file.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage = tmp.path().join("commandcode").join("usage.json");
    assert!(!usage.exists());
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    assert!(usage.exists(), "a fresh provider must get its usage file");
}

#[tokio::test]
async fn counters_written_as_floats_or_strings_still_count() {
    // Reading `7122.0` or `"7122"` as 0 would demote a proven account to a
    // never-succeeded one and hand it the hour ceiling, so the parse tolerates the
    // shapes a JSON writer might produce.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    add_sibling(tmp.path(), "zz-sibling@example.com");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    fs::write(
        provider_dir.join("usage.json"),
        json!({
            "k@example.com": {
                "total_requests": 7122.0,
                "total_successes": "7100",
                "total_failures": 22
            }
        })
        .to_string(),
    )
    .expect("write usage");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let snapshot = record(&mut manager, "k@example.com");
    assert_eq!(
        snapshot["totalSuccesses"], 7100,
        "a string counter was read as 0"
    );
    assert_eq!(
        snapshot["totalRequests"], 7122,
        "a float counter was read as 0"
    );
    assert_eq!(snapshot["totalFailures"], 22);

    // And the consequence that matters: this account keeps the ordinary ceiling.
    manager.record_billing_cooldown("k@example.com", "insufficient credits");
    manager.record_billing_cooldown("k@example.com", "insufficient credits");
    manager.record_billing_cooldown("k@example.com", "insufficient credits");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64();
    let remaining = record(&mut manager, "k@example.com")["cooldownUntil"]
        .as_f64()
        .expect("cooldownUntil")
        - now;
    assert!(
        (600.0 - 0.5..=600.0).contains(&remaining),
        "a proven account whose counters were floats earned the hour ceiling: {remaining}s"
    );
}

fn static_token(email: &str) -> TokenData {
    TokenData {
        access_token: format!("access-{email}"),
        refresh_token: String::new(),
        email: email.to_string(),
        expires_at: "2030-01-01T00:00:00Z".to_string(),
        account_uuid: format!("acct-{email}"),
        provider: ProviderId::generic("commandcode"),
        id_token: None,
        last_refresh_at: None,
        plan_type: None,
        project_id: None,
    }
}

fn never_refresh_manager(auth_dir: PathBuf) -> AccountManager {
    AccountManager::new(
        auth_dir,
        ProviderId::generic("commandcode"),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(async { Err(anyhow::anyhow!("refresh must never run for static keys")) })
        },
        RefreshPolicy {
            kind: RefreshPolicyKind::Never,
            seconds: 0,
        },
    )
}

/// A second credential in the same Pool.
///
/// A Cooldown exists to hand the next request to a sibling, so a Pool that holds one
/// account earns none at all (ADR-0027) — every test about cooldown mechanics therefore
/// needs two accounts. Pass an email that sorts after the account under test where the
/// test reads `snapshots()[0]`.
fn add_sibling(auth_dir: &Path, email: &str) {
    save_token(auth_dir, &static_token(email)).expect("save sibling token");
}

/// A second Codex credential in the same Pool, for the tests whose fixture writes its
/// token file by hand (see [`add_sibling`]).
fn add_codex_sibling(auth_dir: &Path, email: &str) {
    fs::write(
        auth_dir.join("codex").join(format!("{email}.json")),
        json!({
            "access_token": format!("sk-{email}"),
            "refresh_token": "",
            "email": email,
            "type": "codex",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write sibling token");
}

/// The listed record for one account, so a test reads the row it means rather than the
/// row that happens to sort first.
fn record(manager: &mut AccountManager, email: &str) -> Value {
    manager
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot["email"] == email)
        .unwrap_or_else(|| panic!("{email} is missing from the payload"))
}

#[tokio::test]
async fn a_pool_of_one_never_earns_a_cooldown() {
    // ADR-0027. A Cooldown is a Rotation signal — "hand the next request to the
    // sibling" — and a Pool that holds one account has no sibling. Parking it
    // withholds the only way this Provider has to serve, and the client gets a local
    // 503 in place of the vendor's own answer, which is the one thing it could act on.
    //
    // All three duration policies are covered, because all three used to end the same
    // way for a lone account: a ten-minute billing park, a 24-hour reauth park, and an
    // hour-long never-succeeded park.
    let tmp = tempdir().expect("tempdir");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("solo.json"),
        json!({
            "access_token": "sk-solo",
            "refresh_token": "",
            "email": "solo@example.com",
            "type": "codex",
            "expired": "9999-12-31T23:59:59Z",
            "account_uuid": ""
        })
        .to_string(),
    )
    .expect("write codex token");
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| Box::pin(async { anyhow::bail!("unused refresh") }),
        RefreshPolicy::default(),
    );
    manager.load().expect("load accounts");
    assert_eq!(manager.account_count(), 1);

    let outcomes: [(&str, &str, &str); 3] = [
        ("upstream", "400", "upstream: 400"),
        (
            "billing",
            "insufficient credits",
            "billing: insufficient credits",
        ),
        // The tell CONTEXT.md names for a Reauth, which a truncated error would lose.
        ("auth", "invalid_grant", "re-run login"),
    ];
    for (kind, detail, expected) in outcomes {
        match kind {
            "billing" => manager.record_billing_cooldown("solo@example.com", detail),
            "auth" => manager.record_refresh_exhausted("solo@example.com", "invalid_grant"),
            _ => manager.record_failure("solo@example.com", kind, Some(detail), None),
        }

        let snapshot = record(&mut manager, "solo@example.com");
        assert_eq!(
            snapshot["available"], true,
            "a lone account was withheld after a {kind} failure"
        );
        assert_eq!(
            snapshot["cooldownUntil"], 0.0,
            "a lone account earned a {kind} cooldown"
        );
        assert!(
            snapshot["lastError"]
                .as_str()
                .is_some_and(|error| error.contains(expected)),
            "the failure itself must still be reported as {expected:?}: {}",
            snapshot["lastError"]
        );
        assert!(
            snapshot["lastFailureAt"].as_str().is_some(),
            "the failure timestamp must still be recorded"
        );
        assert_eq!(
            manager
                .next_account()
                .expect("the lone account")
                .token
                .email,
            "solo@example.com",
            "rotation refused the only account in the Pool"
        );
    }

    // The failure counters keep climbing: the rule is about withholding an account
    // from Rotation, not about pretending the request went well. `totalFailures` counts
    // two, not three, because `record_billing_cooldown` rides on an outcome the request
    // already recorded (ADR-0015) while the streak counts the rejection itself.
    let snapshot = record(&mut manager, "solo@example.com");
    assert_eq!(snapshot["failureCount"], 3);
    assert_eq!(snapshot["totalFailures"], 2);
    assert_eq!(snapshot["totalSuccesses"], 0);

    // And one sibling is all it takes to put the mechanism back: the pool is no longer
    // a Pool of one, so the cooldown is earned again and rotation falls through to the
    // account that can still serve.
    add_codex_sibling(tmp.path(), "zed@example.com");
    manager.reload().expect("reach two accounts");
    manager.record_billing_cooldown("solo@example.com", "insufficient credits");
    let snapshot = record(&mut manager, "solo@example.com");
    assert_eq!(snapshot["available"], false);
    assert!(snapshot["cooldownUntil"].as_f64().unwrap_or(0.0) > 0.0);
    assert_eq!(
        manager.next_account().expect("the sibling").token.email,
        "zed@example.com"
    );
}

fn persisted(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read usage.json"))
        .expect("parse usage.json")
}

#[tokio::test]
async fn usage_counters_survive_a_manager_rebuild() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    manager.record_success(
        "k@example.com",
        Some(&UsageData {
            input_tokens: 33,
            output_tokens: 120,
            cache_creation_input_tokens: 7,
            cache_creation_1h_input_tokens: 5,
            cache_read_input_tokens: 4,
            reasoning_output_tokens: 13,
        }),
        "claude-fable-5-1",
    );
    manager.record_failure("k@example.com", "upstream", Some("boom"), None);

    // AC-1..AC-3: a fresh manager over the same auth dir sees the totals.
    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("reload");
    let snapshot = &rebuilt.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 2);
    assert_eq!(snapshot["totalSuccesses"], 1);
    assert_eq!(snapshot["totalFailures"], 1);
    assert_eq!(snapshot["totalInputTokens"], 33);
    assert_eq!(snapshot["totalOutputTokens"], 120);
    assert_eq!(snapshot["totalCacheCreationInputTokens"], 7);
    // The long-retention share travels under the name the status view reads;
    // a value distinct from the total so a crossed field cannot pass.
    assert_eq!(snapshot["totalCacheCreation1hInputTokens"], 5);
    assert_eq!(snapshot["totalCacheReadInputTokens"], 4);
    assert_eq!(snapshot["totalReasoningOutputTokens"], 13);
    // AC-2: the failure wall itself is not persisted — fresh process retries.
    assert_eq!(snapshot["available"], true);
}

#[tokio::test]
async fn usage_file_lies_per_provider_and_keeps_a_record_it_cannot_serve() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    // AC-4: a usage.json entry for an email with no token is ignored...
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    let usage_path = provider_dir.join("usage.json");
    fs::write(
        &usage_path,
        json!({
            "k@example.com": {"total_requests": 5, "total_input_tokens": 50},
            "ghost@example.com": {"total_requests": 99}
        })
        .to_string(),
    )
    .expect("write usage");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let live = manager
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "k@example.com")
        .expect("the loaded account");
    assert_eq!(live["totalRequests"], 5);
    assert_eq!(live["totalInputTokens"], 50);
    assert!(manager.account("ghost@example.com").is_none());

    // ...and since usage-after-removal a record the relay cannot serve is kept in the
    // file and listed as an account that cannot serve, instead of being dropped. That
    // reverses the second half of AC-4: the traffic behind the record happened, and a
    // report that shed it would stop reconciling the day the credential was removed.
    manager.record_success("k@example.com", None, "claude-fable-5-1");
    let stored = persisted(&usage_path);
    assert_eq!(
        stored["ghost@example.com"]["total_requests"], 99,
        "a record whose credential is gone was dropped from the file"
    );
    let listed = manager
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "ghost@example.com")
        .expect("the record is listed");
    assert_eq!(listed["totalRequests"], 99);
    assert_eq!(listed["available"], false);
}

#[tokio::test]
async fn corrupted_usage_file_starts_from_zero() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    fs::write(provider_dir.join("usage.json"), "{not json").expect("write junk");

    // AC-5: permissive load, zeros, and startup is not broken.
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load survives corruption");
    let snapshot = &manager.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 0);

    // The next write replaces the junk with valid JSON.
    manager.record_success("k@example.com", None, "claude-fable-5-1");
    assert_eq!(
        persisted(&provider_dir.join("usage.json"))["k@example.com"]["total_requests"],
        1
    );
}

#[tokio::test]
async fn token_refresh_keeps_the_counters() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("k@example.com", None, "claude-fable-5-1");
    assert_eq!(manager.snapshots()[0]["totalRequests"], 1);

    // Spec: token rotation must not reset usage counters. Rotate for
    // real so reload() takes the `updated` branch (where the resets live).
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "rotated-access".to_string(),
            ..static_token("k@example.com")
        },
    )
    .expect("rotate token");
    manager.reload().expect("reload");
    assert_eq!(manager.snapshots()[0]["totalRequests"], 1);
    assert_eq!(manager.snapshots()[0]["totalSuccesses"], 1);
}

/// usage-by-model AC-1/AC-2: successes accumulate per model, per account.
#[tokio::test]
async fn per_model_counters_accumulate_per_account() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save token");
    save_token(tmp.path(), &static_token("b@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let usage = |input: i64| UsageData {
        input_tokens: input,
        output_tokens: 10,
        cache_creation_input_tokens: 1,
        cache_creation_1h_input_tokens: 0,
        cache_read_input_tokens: 2,
        reasoning_output_tokens: 3,
    };
    // Each outcome counts its own request (ADR-0015).
    manager.record_success("a@example.com", Some(&usage(100)), "claude-fable-5-1");
    manager.record_success("a@example.com", Some(&usage(200)), "claude-fable-5-1");
    manager.record_success("a@example.com", Some(&usage(400)), "claude-sonnet-4-5");
    manager.record_success("b@example.com", Some(&usage(800)), "claude-fable-5-1");

    let snapshots = manager.snapshots();
    let by_email = |email: &str| -> Value {
        snapshots
            .iter()
            .find(|snapshot| snapshot["email"] == email)
            .expect("account present")
            .clone()
    };

    // AC-3: name-sorted array of per-model counters.
    let a_models = by_email("a@example.com")["models"].clone();
    assert_eq!(a_models[0]["model"], "claude-fable-5-1");
    assert_eq!(a_models[0]["successes"], 2);
    assert_eq!(a_models[0]["inputTokens"], 300);
    assert_eq!(a_models[0]["outputTokens"], 20);
    assert_eq!(a_models[0]["cacheCreationInputTokens"], 2);
    assert_eq!(a_models[0]["cacheReadInputTokens"], 4);
    assert_eq!(a_models[0]["reasoningOutputTokens"], 6);
    assert_eq!(a_models[1]["model"], "claude-sonnet-4-5");
    assert_eq!(a_models[1]["successes"], 1);
    assert_eq!(a_models[1]["inputTokens"], 400);

    // AC-2: the same model on another account stays separate.
    let b_models = by_email("b@example.com")["models"].clone();
    assert_eq!(b_models.as_array().expect("array").len(), 1);
    assert_eq!(b_models[0]["inputTokens"], 800);
}

/// usage-by-model AC-4: per-model counters survive a manager rebuild, and a
/// pre-existing file without `models` loads with totals intact.
#[tokio::test]
async fn per_model_counters_persist_and_tolerate_legacy_files() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success(
        "k@example.com",
        Some(&UsageData {
            input_tokens: 33,
            output_tokens: 120,
            cache_creation_input_tokens: 7,
            cache_creation_1h_input_tokens: 0,
            cache_read_input_tokens: 4,
            reasoning_output_tokens: 13,
        }),
        "claude-fable-5-1",
    );

    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let stored = persisted(&usage_file);
    assert_eq!(
        stored["k@example.com"]["models"]["claude-fable-5-1"]["input_tokens"],
        33
    );

    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("reload");
    let models = rebuilt.snapshots()[0]["models"].clone();
    assert_eq!(models[0]["model"], "claude-fable-5-1");
    assert_eq!(models[0]["successes"], 1);
    assert_eq!(models[0]["outputTokens"], 120);

    // AC-4 second half: a file written before this change has no `models`
    // key; the account totals still load and the model list is empty.
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 9,
                "total_successes": 8,
                "total_failures": 1,
                "total_input_tokens": 500,
                "total_output_tokens": 600,
                "total_cache_creation_input_tokens": 1,
                "total_cache_read_input_tokens": 2,
                "total_reasoning_output_tokens": 3
            }
        })
        .to_string(),
    )
    .expect("write legacy usage.json");
    let mut legacy = never_refresh_manager(tmp.path().to_path_buf());
    legacy.load().expect("load legacy");
    let snapshot = &legacy.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 9);
    assert_eq!(snapshot["totalInputTokens"], 500);
    assert_eq!(
        snapshot["models"].as_array().expect("array").len(),
        0,
        "no attribution for pre-existing history"
    );
}

/// usage-by-model: a success with no usage block (the count-tokens route,
/// or a 2xx whose usage will not parse) still belongs to the model that
/// served it. Without this, per-model `ok` counts drift below the
/// account's for reasons unrelated to the no-backfill gap.
#[tokio::test]
async fn a_success_without_usage_still_counts_against_its_model() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    manager.record_success("k@example.com", None, "claude-fable-5-1");
    manager.record_success(
        "k@example.com",
        Some(&UsageData {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: 0,
            cache_creation_1h_input_tokens: 0,
            cache_read_input_tokens: 0,
            reasoning_output_tokens: 0,
        }),
        "claude-fable-5-1",
    );

    let snapshot = &manager.snapshots()[0];
    assert_eq!(snapshot["totalSuccesses"], 2);
    let models = snapshot["models"].clone();
    assert_eq!(models[0]["model"], "claude-fable-5-1");
    // Both successes counted; only the second carried tokens.
    assert_eq!(models[0]["successes"], 2);
    assert_eq!(models[0]["inputTokens"], 10);
    assert_eq!(models[0]["outputTokens"], 20);
}

/// usage-by-model AC-4: a `models` sub-object that is not an object, or
/// holds junk entries, degrades to no attribution — never a failed load.
#[tokio::test]
async fn a_corrupt_models_block_loads_as_no_attribution() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 5,
                "total_successes": 5,
                "models": "not-an-object"
            }
        })
        .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let snapshot = &manager.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 5);
    assert_eq!(snapshot["models"].as_array().expect("array").len(), 0);
}

/// usage-trend AC-1/AC-2: outcomes land in a bucket keyed by the local
/// calendar day, carrying the same eight counters as the cumulative
/// record. Two outcomes on one day accumulate into one bucket.
#[tokio::test]
async fn outcomes_accumulate_into_one_bucket_per_local_day() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    manager.record_success(
        "k@example.com",
        Some(&UsageData {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: 1,
            cache_creation_1h_input_tokens: 0,
            cache_read_input_tokens: 2,
            reasoning_output_tokens: 3,
        }),
        "claude-fable-5-1",
    );
    manager.record_success(
        "k@example.com",
        Some(&UsageData {
            input_tokens: 100,
            output_tokens: 200,
            cache_creation_input_tokens: 0,
            cache_creation_1h_input_tokens: 0,
            cache_read_input_tokens: 0,
            reasoning_output_tokens: 0,
        }),
        "claude-fable-5-1",
    );
    manager.record_failure("k@example.com", "upstream", Some("boom"), None);

    let days = manager.snapshots()[0]["days"].clone();
    let days = days.as_array().expect("days array");
    // AC-1: one bucket, not one per outcome.
    assert_eq!(days.len(), 1, "one bucket per day: {days:?}");
    let today = &days[0];
    // AC-2: the same eight counters as the cumulative record.
    assert_eq!(today["requests"], 3);
    assert_eq!(today["successes"], 2);
    assert_eq!(today["failures"], 1);
    assert_eq!(today["inputTokens"], 110);
    assert_eq!(today["outputTokens"], 220);
    assert_eq!(today["cacheCreationInputTokens"], 1);
    assert_eq!(today["cacheReadInputTokens"], 2);
    assert_eq!(today["reasoningOutputTokens"], 3);
    // The key is a local calendar date.
    let date = today["date"].as_str().expect("date string");
    assert_eq!(date.len(), 10, "YYYY-MM-DD: {date}");
    assert_eq!(date, chrono::Local::now().format("%Y-%m-%d").to_string());
}

/// usage-trend AC-3/AC-4: buckets persist and reload, a file written
/// before this change loads with none, and buckets past the 90-day
/// window are dropped on write.
#[tokio::test]
async fn daily_buckets_persist_and_are_trimmed_to_the_window() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");

    // AC-3: a bucket survives a manager rebuild.
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    manager.record_success("k@example.com", None, "model-a");
    let stored = persisted(&usage_file);
    assert_eq!(stored["k@example.com"]["days"][&today]["requests"], 1);

    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("reload");
    let days = rebuilt.snapshots()[0]["days"].clone();
    assert_eq!(days.as_array().expect("array").len(), 1);
    assert_eq!(days[0]["date"], today);
    assert_eq!(days[0]["requests"], 1);

    // AC-4: a file holding an ancient bucket and a recent one keeps only
    // what falls inside the window, once a write happens.
    let stale = (chrono::Local::now() - chrono::Duration::days(120))
        .format("%Y-%m-%d")
        .to_string();
    let recent = (chrono::Local::now() - chrono::Duration::days(10))
        .format("%Y-%m-%d")
        .to_string();
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 9,
                "days": {
                    stale.clone(): {"requests": 5, "input_tokens": 500},
                    recent.clone(): {"requests": 3, "input_tokens": 300}
                }
            }
        })
        .to_string(),
    )
    .expect("write");

    let mut trimmed = never_refresh_manager(tmp.path().to_path_buf());
    trimmed.load().expect("load");
    // Both load; the window is applied when the file is next written.
    trimmed.record_success("k@example.com", None, "model-a");
    let stored = persisted(&usage_file);
    let days = stored["k@example.com"]["days"]
        .as_object()
        .expect("days map");
    assert!(!days.contains_key(&stale), "stale bucket kept: {days:?}");
    assert!(
        days.contains_key(&recent),
        "recent bucket dropped: {days:?}"
    );
    assert_eq!(days[&recent]["requests"], 3);

    // AC-3 second half: a file with no `days` key loads with none.
    fs::write(
        &usage_file,
        json!({"k@example.com": {"total_requests": 7, "total_successes": 7}}).to_string(),
    )
    .expect("write legacy");
    let mut legacy = never_refresh_manager(tmp.path().to_path_buf());
    legacy.load().expect("load legacy");
    let snapshot = &legacy.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 7);
    assert_eq!(snapshot["days"].as_array().expect("array").len(), 0);
}

/// usage-trend AC-1: every writer of a cumulative counter writes its
/// bucket too. `record_refresh_exhausted` is the fourth, and it was
/// missed: cumulative failures and the sum of daily failures would
/// diverge on every reauth lockout, permanently.
#[tokio::test]
async fn a_reauth_lockout_lands_in_the_daily_bucket_too() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    // Two requests, two outcomes: the relay counts an attempt before each.
    manager.record_failure("k@example.com", "upstream", Some("boom"), None);
    manager.record_refresh_exhausted("k@example.com", "expired");

    let snapshot = &manager.snapshots()[0];
    let cumulative = snapshot["totalFailures"].as_i64().expect("failures");
    let bucketed: i64 = snapshot["days"]
        .as_array()
        .expect("days")
        .iter()
        .map(|day| day["failures"].as_i64().unwrap_or(0))
        .sum();
    assert_eq!(cumulative, 2, "both failures counted cumulatively");
    assert_eq!(
        bucketed, cumulative,
        "daily failures must reconcile with the cumulative count"
    );
}

/// usage-trend AC-4: the window bounds memory too, not only the file.
/// `persist_usage` trimmed the copy it wrote while `state.days` kept every
/// bucket for the life of the process, so a long-lived relay served an
/// admin payload holding more history than its own file.
#[tokio::test]
async fn in_memory_buckets_are_trimmed_not_only_the_written_copy() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let stale = (chrono::Local::now() - chrono::Duration::days(200))
        .format("%Y-%m-%d")
        .to_string();
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({"k@example.com": {"days": {stale.clone(): {"requests": 5}}}}).to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let dates: Vec<String> = manager.snapshots()[0]["days"]
        .as_array()
        .expect("days")
        .iter()
        .filter_map(|day| day["date"].as_str().map(str::to_string))
        .collect();
    assert!(
        !dates.contains(&stale),
        "the payload serves a bucket the file no longer holds: {dates:?}"
    );
}

/// A refusal must survive a restart like every other outcome: it counts
/// its own request, so a refusal lost to a restart would take its request
/// with it and leave the reloaded totals short.
#[tokio::test]
async fn a_refusal_survives_a_restart() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    manager.record_refusal("k@example.com");

    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("reload");
    let snapshot = &rebuilt.snapshots()[0];
    let requests = snapshot["totalRequests"].as_i64().expect("requests");
    let ok = snapshot["totalSuccesses"].as_i64().expect("ok");
    let failed = snapshot["totalFailures"].as_i64().expect("failed");
    assert_eq!(
        requests,
        ok + failed,
        "a refusal lost on restart leaves a permanent gap: \
         {requests} requests, {ok} ok, {failed} failed"
    );
}

/// AC-4's window is 90 days inclusive of today. Nothing pinned the size
/// itself: `RETENTION_DAYS` could move to 80 or 100 and every test stayed
/// green, because the others test the comparison, not the span.
#[tokio::test]
async fn the_retention_window_is_ninety_days_inclusive() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let day = |back: i64| {
        (chrono::Local::now() - chrono::Duration::days(back))
            .format("%Y-%m-%d")
            .to_string()
    };
    // 89 back is the oldest day inside a 90-day inclusive window; 90 is
    // the first one outside it.
    let (inside, edge, outside) = (day(88), day(89), day(90));
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "days": {
                    inside.clone(): {"requests": 1},
                    edge.clone(): {"requests": 1},
                    outside.clone(): {"requests": 1}
                }
            }
        })
        .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let stored = persisted(&usage_file);
    let days = stored["k@example.com"]["days"]
        .as_object()
        .expect("days map");
    assert!(days.contains_key(&inside), "88 days back must survive");
    assert!(days.contains_key(&edge), "89 days back is the window edge");
    assert!(
        !days.contains_key(&outside),
        "90 days back is outside a 90-day inclusive window: {days:?}"
    );
}

/// Counters written by an older binary can hold attempts that never
/// reached an outcome. At load there is nothing in flight, so the gap is
/// knowable: a request that did not succeed failed. Reconciling on load
/// makes the panels add up instead of carrying the old leak forever.
#[tokio::test]
async fn a_historical_gap_is_reconciled_on_load() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 1530,
                "total_successes": 1524,
                "total_failures": 0,
                "days": {
                    today.clone(): {"requests": 11, "successes": 10, "failures": 0}
                }
            }
        })
        .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let snapshot = &manager.snapshots()[0];

    let requests = snapshot["totalRequests"].as_i64().expect("requests");
    let ok = snapshot["totalSuccesses"].as_i64().expect("ok");
    let failed = snapshot["totalFailures"].as_i64().expect("failed");
    assert_eq!(requests, 1530, "attempts are not rewritten");
    assert_eq!(ok, 1524, "successes are not invented");
    assert_eq!(failed, 6, "the gap becomes what it was: failures");
    assert_eq!(requests, ok + failed);

    let day = &snapshot["days"][0];
    assert_eq!(day["requests"], 11);
    assert_eq!(day["successes"], 10);
    assert_eq!(day["failures"], 1, "the bucket reconciles too");
}

/// The payload never serves a bucket outside the window, even on a
/// process that has recorded nothing since the window moved past it.
/// `today()` trims, but only a recorder calls it.
#[tokio::test]
async fn an_idle_process_does_not_serve_stale_buckets() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let stale = (chrono::Local::now() - chrono::Duration::days(200))
        .format("%Y-%m-%d")
        .to_string();
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({"k@example.com": {"days": {stale.clone(): {"requests": 5, "failures": 5}}}})
            .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    // No recorder runs: the process is idle.
    let dates: Vec<String> = manager.snapshots()[0]["days"]
        .as_array()
        .expect("days")
        .iter()
        .filter_map(|day| day["date"].as_str().map(str::to_string))
        .collect();
    assert!(
        !dates.contains(&stale),
        "an idle process serves a bucket outside the window: {dates:?}"
    );
}

/// AC-5, over every public recorder rather than one path: no sequence of
/// calls can put `requests` and `successes + failures` out of step,
/// cumulatively or in any bucket. Eight P1s and one P0 across five review
/// rounds were all one call site forgetting this; a table over the whole
/// surface is what a prose invariant could not give.
#[tokio::test]
async fn no_sequence_of_outcomes_can_break_the_invariant() {
    struct Case {
        name: &'static str,
        calls: Vec<&'static str>,
        /// The counts the sequence must produce: requests, ok, failed.
        want: (i64, i64, i64),
    }

    let usage = UsageData {
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
        cache_read_input_tokens: 0,
        reasoning_output_tokens: 0,
    };
    // Each case is a sequence of calls, applied in order to a fresh
    // account. The names describe what the relay did.
    // Each case names its exact expected counts, not only that they
    // balance: asserting balance alone cannot tell "counted correctly"
    // from "attempt and outcome both dropped".
    let case = |name, calls, want| Case { name, calls, want };
    // A counter counts outcomes (ADR-0015): each recorder below counts
    // the request it is reporting on, so the expected counts are simply
    // how many outcomes the sequence produced.
    let cases = vec![
        case("one success", vec!["success"], (1, 1, 0)),
        case("one failure", vec!["failure"], (1, 0, 1)),
        case("one refusal", vec!["refusal"], (1, 0, 1)),
        case("one reauth lockout", vec!["exhausted"], (1, 0, 1)),
        // A billing rejection: one outcome, then health applied on top.
        // `record_billing_cooldown` must not count a second request.
        case(
            "refusal then billing cooldown",
            vec!["refusal", "billing"],
            (1, 0, 1),
        ),
        // A path that records twice inflates `requests` rather than
        // corrupting the balance: with nothing to refuse against, the
        // seam counts both (AC-7).
        case(
            "a double-recording path counts twice",
            vec!["refusal", "failure"],
            (2, 0, 2),
        ),
        // Every outcome kind on one account, in the daily bucket as well as the
        // totals.
        case(
            "a success, a failure and a reauth lockout",
            vec!["success", "failure", "exhausted"],
            (3, 1, 2),
        ),
        // Failover: two outcomes on one account.
        case(
            "failover across two outcomes",
            vec!["failure", "success"],
            (2, 1, 1),
        ),
        // Concurrent, as an async relay produces: both count, neither is
        // refused. This is the round-4 P0, which a per-account flag lost
        // (AC-6).
        case(
            "two concurrent successes",
            vec!["success", "success"],
            (2, 2, 0),
        ),
        case(
            "a burst of six concurrent outcomes",
            vec![
                "success", "success", "failure", "success", "refusal", "success",
            ],
            (6, 4, 2),
        ),
        // Health applied with no outcome at all counts nothing.
        case("billing cooldown alone", vec!["billing"], (0, 0, 0)),
    ];

    for Case { name, calls, want } in cases {
        let (want_requests, want_ok, want_failed) = want;
        let tmp = tempdir().expect("tempdir");
        save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
        let mut manager = never_refresh_manager(tmp.path().to_path_buf());
        manager.load().expect("load");
        for call in &calls {
            match *call {
                "success" => manager.record_success("k@example.com", Some(&usage), "model-a"),
                "failure" => {
                    manager.record_failure("k@example.com", "upstream", Some("boom"), None);
                }
                "refusal" => manager.record_refusal("k@example.com"),
                "exhausted" => manager.record_refresh_exhausted("k@example.com", "expired"),
                "billing" => manager.record_billing_cooldown("k@example.com", "insufficient"),
                other => panic!("unknown call {other}"),
            }
        }

        let snapshot = &manager.snapshots()[0];
        let requests = snapshot["totalRequests"].as_i64().expect("requests");
        let ok = snapshot["totalSuccesses"].as_i64().expect("ok");
        let failed = snapshot["totalFailures"].as_i64().expect("failed");
        assert_eq!(
            (requests, ok, failed),
            (want_requests, want_ok, want_failed),
            "{name}: got {requests} requests, {ok} ok, {failed} failed"
        );
        assert_eq!(requests, ok + failed, "{name}: unbalanced");
        // Every bucket, not only the first: a sequence producing two, the
        // second unbalanced, would otherwise pass.
        for day in snapshot["days"].as_array().expect("days") {
            assert_eq!(
                day["requests"].as_i64().expect("day requests"),
                day["successes"].as_i64().expect("day ok")
                    + day["failures"].as_i64().expect("day failed"),
                "{name}: bucket disagrees: {day}"
            );
        }
    }
}

/// The invariant survives a restart: a reloaded account settles its next
/// outcome against its own attempt, not against the attempts it already
/// closed before the process died.
#[tokio::test]
async fn the_invariant_holds_across_a_restart() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_failure("k@example.com", "upstream", Some("boom"), None);

    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("reload");
    // Fresh outcomes after the restart, each counting its own request.
    rebuilt.record_success("k@example.com", None, "model-a");
    rebuilt.record_refusal("k@example.com");

    let snapshot = &rebuilt.snapshots()[0];
    let requests = snapshot["totalRequests"].as_i64().expect("requests");
    let ok = snapshot["totalSuccesses"].as_i64().expect("ok");
    let failed = snapshot["totalFailures"].as_i64().expect("failed");
    assert_eq!(requests, 3, "three outcomes, three requests");
    assert_eq!(ok, 1);
    assert_eq!(failed, 2);
    assert_eq!(requests, ok + failed);

    // Each outcome counts its own request (ADR-0015).
    rebuilt.record_refusal("k@example.com");
    let snapshot = &rebuilt.snapshots()[0];
    let requests = snapshot["totalRequests"].as_i64().expect("requests");
    let ok = snapshot["totalSuccesses"].as_i64().expect("ok");
    let failed = snapshot["totalFailures"].as_i64().expect("failed");
    assert_eq!(
        requests,
        ok + failed,
        "{requests} requests, {ok} ok, {failed} failed"
    );
}

/// A file written before the seam existed can hold more outcomes than
/// attempts — the direction the first repair did not cover. An outcome
/// implies an attempt, so the attempts rise to meet them: never the
/// reverse, which would discard a recorded outcome.
#[tokio::test]
async fn load_repairs_outcomes_that_exceed_their_attempts() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 30,
                "total_successes": 0,
                "total_failures": 31,
                "days": {
                    today.clone(): {"requests": 2, "successes": 0, "failures": 3}
                }
            }
        })
        .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let snapshot = &manager.snapshots()[0];

    assert_eq!(
        snapshot["totalRequests"], 31,
        "attempts rise to the outcomes"
    );
    assert_eq!(snapshot["totalFailures"], 31, "no outcome is discarded");
    assert_eq!(snapshot["totalSuccesses"], 0);
    let day = &snapshot["days"][0];
    assert_eq!(day["requests"], 3, "the bucket rises too");
    assert_eq!(day["failures"], 3);
}

/// The repair reaches disk at load, not at the next outcome: an account
/// that serves nothing after a restart must not leave a stale file behind
/// a corrected panel.
/// AC-8: repair is a migration, not a running behaviour. A gap can no
/// longer be created, so once an old file is repaired the next load of
/// that same file must find nothing to do. A repair that fired every
/// load would be a repair that could keep rewriting history.
#[tokio::test]
async fn a_repaired_file_is_not_repaired_again() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    // A file from the old scheme: attempts counted at dispatch, six of
    // them never reaching an outcome. This is the operator's real file.
    fs::write(
        &usage_file,
        json!({
            "k@example.com": {
                "total_requests": 1404,
                "total_successes": 1398,
                "total_failures": 0,
                "days": {today.clone(): {"requests": 10, "successes": 7, "failures": 0}}
            }
        })
        .to_string(),
    )
    .expect("write legacy");

    let mut first = never_refresh_manager(tmp.path().to_path_buf());
    first.load().expect("load");
    let repaired = persisted(&usage_file);
    let account = &repaired["k@example.com"];
    assert_eq!(account["total_requests"], 1404);
    assert_eq!(account["total_failures"], 6, "the gap was not closed");
    assert_eq!(account["days"][&today]["failures"], 3);

    // The same file, loaded again: nothing left to repair, and nothing
    // changed. Byte-identical, not merely balanced.
    let after_first = fs::read_to_string(&usage_file).expect("read");
    let mut second = never_refresh_manager(tmp.path().to_path_buf());
    second.load().expect("reload");
    let after_second = fs::read_to_string(&usage_file).expect("read");
    assert_eq!(
        after_first, after_second,
        "a repaired file was repaired again"
    );
}

#[tokio::test]
async fn the_repair_is_written_at_load_not_at_the_next_request() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let usage_file = tmp.path().join("commandcode").join("usage.json");
    fs::create_dir_all(usage_file.parent().expect("parent")).expect("mkdir");
    fs::write(
        &usage_file,
        json!({"k@example.com": {"total_requests": 30, "total_successes": 0, "total_failures": 31}})
            .to_string(),
    )
    .expect("write");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    // No request served since the restart.
    let stored = persisted(&usage_file);
    let entry = &stored["k@example.com"];
    assert_eq!(
        entry["total_requests"], 31,
        "the file still disagrees with the panel: {entry}"
    );
    assert_eq!(entry["total_failures"], 31);
}

/// The invariant under two attempts in flight on one account — ordinary
/// for an async relay, since rotation is in-flight-blind and the manager
/// lock is released before the upstream call. A per-account flag cannot
/// tell R2's first outcome from R1's second, so it destroyed a real
/// success and its tokens.
#[tokio::test]
async fn two_attempts_in_flight_both_reach_an_outcome() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let usage = UsageData {
        input_tokens: 100,
        output_tokens: 10,
        cache_creation_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
        cache_read_input_tokens: 0,
        reasoning_output_tokens: 0,
    };

    manager.record_success("k@example.com", Some(&usage), "model-a");
    manager.record_success("k@example.com", Some(&usage), "model-a");

    let snapshot = &manager.snapshots()[0];
    assert_eq!(snapshot["totalRequests"], 2);
    assert_eq!(snapshot["totalSuccesses"], 2, "an outcome was destroyed");
    assert_eq!(snapshot["totalFailures"], 0);
    // The tokens and the model row of the second success must survive.
    assert_eq!(snapshot["totalInputTokens"], 200, "billed tokens lost");
    assert_eq!(snapshot["models"][0]["successes"], 2, "model row lost");
}

/// A reauth lockout must survive the failure its caller records
/// afterwards: `record_refresh_exhausted` already settled that attempt
/// with a 24-hour cooldown, and a 2-second one re-selects the account
/// into a failure loop.
#[tokio::test]
async fn a_reauth_lockout_is_not_clobbered_by_the_paired_failure() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("k@example.com")).expect("save token");
    add_sibling(tmp.path(), "zz-sibling@example.com");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    };

    manager.record_refresh_exhausted("k@example.com", "expired");
    manager.record_failure(
        "k@example.com",
        "auth",
        Some("token refresh declined"),
        None,
    );

    let snapshot = record(&mut manager, "k@example.com");
    let remaining = snapshot["cooldownUntil"].as_f64().unwrap_or(0.0) - now();
    assert!(
        (86_400.0 - 0.5..=86_400.0).contains(&remaining),
        "the 24h lockout collapsed to {remaining:.0}s"
    );
    assert!(
        snapshot["lastError"]
            .as_str()
            .is_some_and(|e| e.contains("re-run login")),
        "the operator's instruction was overwritten: {}",
        snapshot["lastError"]
    );
}

#[tokio::test]
async fn a_pinned_account_on_cooldown_falls_through_to_rotation() {
    // Affinity is a preference, never a pin. Cache efficiency does not get
    // to outrank availability: when the account a conversation was using
    // goes on Cooldown, the next turn takes another rather than waiting.
    let tmp = tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com"] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: format!("access-{email}"),
                refresh_token: format!("refresh-{email}"),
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
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        ProviderId::anthropic(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(
                async move { Err(RefreshTokenExhaustedError::new("unused", None, None).into()) },
            )
        },
        RefreshPolicy {
            kind: RefreshPolicyKind::ExpiresLead,
            seconds: 60,
        },
    );
    manager.reload().expect("reload");

    let first = manager
        .account_for("conversation-a")
        .account
        .expect("an account");
    let pinned = first.token.email.clone();

    // The same conversation keeps the same account while it is healthy.
    let again = manager
        .account_for("conversation-a")
        .account
        .expect("an account");
    assert_eq!(again.token.email, pinned);

    // Once it is benched, the conversation moves rather than stalling.
    manager.record_failure(&pinned, "upstream", Some("503"), None);
    let after = manager
        .account_for("conversation-a")
        .account
        .expect("availability outranks cache locality");
    assert_ne!(after.token.email, pinned);
}

#[tokio::test]
async fn a_conversation_that_failed_over_stays_on_the_account_that_rescued_it() {
    // Failover re-selects through `account_for`, so a fall-through does not
    // merely pick another account for this attempt -- it re-records the
    // affinity. That is what heals a bad pin: the conversation moves to the
    // account that actually served it and stays there once the first one
    // recovers, instead of steering back into a rejection every turn.
    //
    // Only the recovery separates the two behaviours. While the first
    // account is still benched, a stale pin and a moved pin both yield the
    // healthy account, so the assertion has to come after it is well again.
    let tmp = tempdir().expect("tempdir");
    for email in ["alice@example.com", "bob@example.com"] {
        save_token(
            tmp.path(),
            &TokenData {
                access_token: format!("access-{email}"),
                refresh_token: format!("refresh-{email}"),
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
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        ProviderId::anthropic(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(
                async move { Err(RefreshTokenExhaustedError::new("unused", None, None).into()) },
            )
        },
        RefreshPolicy {
            kind: RefreshPolicyKind::ExpiresLead,
            seconds: 60,
        },
    );
    manager.reload().expect("reload");

    // Attempt one of a request: the conversation is pinned to whoever it drew.
    let drew = manager
        .account_for("conversation-a")
        .account
        .expect("an account")
        .token
        .email
        .clone();

    // That upstream rejects it, and attempt two of the same request falls
    // through to the account that goes on to serve the client.
    manager.record_failure(&drew, "billing", Some("insufficient credits"), None);
    let rescued = manager
        .account_for("conversation-a")
        .account
        .expect("failover had no second account")
        .token
        .email
        .clone();
    assert_ne!(rescued, drew);

    // The first account recovers, so it becomes selectable again.
    manager.record_success(&drew, None, "claude-sonnet-4-6");

    // The next turn must still go to the rescuer. Reaching for `drew` here
    // would mean the pin never moved, and every turn would pay a rejected
    // upstream call before failing over again.
    let next_turn = manager
        .account_for("conversation-a")
        .account
        .expect("an account");
    assert_eq!(
        next_turn.token.email, rescued,
        "failover did not re-pin: the conversation steered back to {drew}, which rejects it"
    );
}

#[tokio::test]
async fn a_removed_credential_keeps_its_usage_record_in_the_payload() {
    // The ask: delete a key, keep its meter. The record outlives the credential in
    // the file, and it stays in the payload as an account that cannot serve — so
    // `status` and `usage` go on counting it and `accounts` goes on listing it
    // (usage-after-removal AC-1, AC-2).
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("stays@example.com")).expect("save token");
    let token_path = save_token(tmp.path(), &static_token("goes@example.com")).expect("save token");
    let usage_path = tmp.path().join("commandcode").join("usage.json");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("stays@example.com", None, "deepseek-v4.1-flash");
    manager.record_success("goes@example.com", None, "deepseek-v4.1-flash");
    assert_eq!(
        persisted(&usage_path)["goes@example.com"]["total_requests"],
        1,
        "the traffic this test removes has to exist first, or it proves nothing"
    );

    // The operator deletes the key, and the relay restarts.
    fs::remove_file(&token_path).expect("remove the token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let entry = manager
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "goes@example.com")
        .expect("a removed key's record left the payload");
    assert_eq!(entry["totalRequests"], 1);
    assert_eq!(
        entry["available"], false,
        "an account with no credential must not read as servable"
    );
    // The liveness defaults of an account that cannot serve: nothing to wait out,
    // nothing attempted since the credential went away.
    assert_eq!(entry["cooldownUntil"], 0.0);
    assert_eq!(entry["failureCount"], 0);
    assert!(entry["lastError"].is_null());
    // The one timestamp that is a record rather than liveness: when it last served
    // is persisted with the counters (last-ok AC-3).
    assert!(entry["lastSuccessAt"].is_string());
    assert!(entry["lastFailureAt"].is_null());
    assert!(entry["lastRefreshAt"].is_null());
    assert!(entry["planType"].is_null());
    assert_eq!(entry["expiresAt"], "");

    // A later write for the surviving account carries the record through, and the
    // record's own counters are not re-derived from the live process.
    manager.record_success("stays@example.com", None, "deepseek-v4.1-flash");
    let file = persisted(&usage_path);
    assert_eq!(file["goes@example.com"]["total_requests"], 1);
    assert_eq!(file["stays@example.com"]["total_requests"], 2);
    assert_eq!(manager.snapshots().len(), 2);
}

/// When a poll is due. Three reasons and no others: no observation yet, an
/// observation older than the interval, or one describing a window that has
/// already rolled. The rolled case is what keeps a five-hour window from
/// reading `n/a` for a whole freshness period after it resets.
#[test]
fn quota_candidates_cover_missing_stale_fresh_and_rolled_snapshots() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    // No observation yet: the account is due.
    assert_eq!(
        manager.quota_candidates(600, 1_793_178_000),
        ["a@example.com".to_string()]
    );

    let snapshot = |observed_at: &str, resets_at: i64| QuotaSnapshot {
        source: "billing".to_string(),
        observed_at: observed_at.to_string(),
        representative: None,
        windows: std::collections::BTreeMap::from([(
            "week".to_string(),
            QuotaWindow {
                used_pct: 12.0,
                resets_at: Some(resets_at),
                status: None,
            },
        )]),
    };

    // Fresh, and its window still running: not due.
    manager.record_quota(
        "a@example.com",
        snapshot("2026-10-28T09:00:00Z", 1_793_546_903),
    );
    let observed = 1_793_178_000;
    assert!(manager.quota_candidates(600, observed).is_empty());

    // The same observation past the interval: due again.
    assert_eq!(
        manager.quota_candidates(600, observed + 601),
        ["a@example.com".to_string()]
    );

    // Fresh but rolled: due on the reset alone.
    manager.record_quota(
        "a@example.com",
        snapshot("2026-10-28T09:00:00Z", observed + 30),
    );
    assert_eq!(
        manager.quota_candidates(600, observed + 60),
        ["a@example.com".to_string()]
    );

    // An older observation never walks a newer one back.
    manager.record_quota(
        "a@example.com",
        snapshot("2026-10-28T08:00:00Z", 1_793_546_903),
    );
    let entry = manager
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "a@example.com")
        .expect("record");
    assert_eq!(entry["quota"]["observedAt"], "2026-10-28T09:00:00Z");
}

/// A snapshot survives a restart, because a five-hour or weekly window keeps
/// running across one and forgetting it would blank the panel until the next
/// request.
#[test]
fn quota_is_persisted_and_read_back_beside_the_usage_counters() {
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_quota(
        "a@example.com",
        QuotaSnapshot {
            source: "headers".to_string(),
            observed_at: "2026-10-28T09:47:39Z".to_string(),
            representative: Some("seven_day".to_string()),
            windows: std::collections::BTreeMap::from([(
                "5h".to_string(),
                QuotaWindow {
                    used_pct: 77.0,
                    resets_at: Some(1_793_188_800),
                    status: Some("allowed".to_string()),
                },
            )]),
        },
    );
    assert!(tmp.path().join("commandcode/quota.json").exists());

    let mut restarted = never_refresh_manager(tmp.path().to_path_buf());
    restarted.load().expect("reload");
    let entry = restarted
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "a@example.com")
        .expect("record");
    assert_eq!(entry["quota"]["source"], "headers");
    assert_eq!(entry["quota"]["windows"]["5h"]["usedPct"], 77.0);
    assert_eq!(entry["quota"]["representative"], "seven_day");
}

#[tokio::test]
async fn rotation_never_hands_out_a_record_without_a_credential() {
    // AC-4: the record is listed and counted, and it is not an account the pool can
    // use. A deleted key must not absorb a request or a failover attempt.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("stays@example.com")).expect("save token");
    save_token(tmp.path(), &static_token("also-stays@example.com")).expect("save token");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    fs::write(
        provider_dir.join("usage.json"),
        json!({"goes@example.com": {"total_requests": 7, "total_successes": 7}}).to_string(),
    )
    .expect("write usage");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    // The serving set and the listed set differ on purpose: two credentials, three
    // records.
    assert_eq!(manager.account_count(), 2);
    assert_eq!(manager.snapshots().len(), 3);
    for _ in 0..4 {
        let next = manager.next_account().expect("an account");
        assert_ne!(
            next.token.email, "goes@example.com",
            "rotation handed out a credential-less record"
        );
    }

    // And with every usable account parked, rotation has nothing to hand out. The
    // record is not a candidate that comes up when the pool runs dry — there is no
    // credential to serve with, and no Cooldown to wait out. A billing cooldown, not an
    // ordinary failure: the ordinary one lasts a second, and a stalled test thread would
    // find the accounts servable again and report a defect that is not there. Two live
    // accounts, because a Pool of one earns no Cooldown at all (ADR-0027).
    for email in ["stays@example.com", "also-stays@example.com"] {
        manager.record_billing_cooldown(email, "insufficient credits");
    }
    assert!(
        manager.next_account().is_none(),
        "rotation fell through to a credential-less record"
    );
}

#[tokio::test]
async fn re_adding_a_credential_resumes_its_usage_record() {
    // AC-5: the same key returns to the same entry, so a re-login resumes the
    // counters instead of starting the operator's history over at zero.
    let tmp = tempdir().expect("tempdir");
    let token_path = save_token(tmp.path(), &static_token("goes@example.com")).expect("save token");
    save_token(tmp.path(), &static_token("stays@example.com")).expect("save token");
    let usage_path = tmp.path().join("commandcode").join("usage.json");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("goes@example.com", None, "deepseek-v4.1-flash");
    fs::remove_file(&token_path).expect("remove the token");

    // The relay keeps serving the account that stayed, so the file is rewritten while
    // the deleted key's record sits in it. That write is the step the test cannot skip:
    // it is what used to drop the record, and without it the entry survives on disk
    // untouched and the resume below proves nothing.
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("stays@example.com", None, "deepseek-v4.1-flash");
    assert_eq!(
        persisted(&usage_path)["goes@example.com"]["total_requests"],
        1,
        "a write for another account dropped the record"
    );

    save_token(tmp.path(), &static_token("goes@example.com")).expect("save the token again");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    let entry = manager
        .snapshots()
        .into_iter()
        .find(|record| record["email"] == "goes@example.com")
        .expect("the re-added credential");
    assert_eq!(
        entry["totalRequests"], 1,
        "a re-added credential started over instead of resuming its record"
    );
    assert_eq!(
        entry["available"], true,
        "the credential is back; it serves"
    );
    manager.record_success("goes@example.com", None, "deepseek-v4.1-flash");
    assert_eq!(
        persisted(&usage_path)["goes@example.com"]["total_requests"],
        2
    );
}

#[tokio::test]
async fn a_removed_credentials_days_age_out_on_the_same_window() {
    // AC-1: the record is carried, not embalmed. Retention reaches it on the same
    // write and by the same cutoff as a live account's buckets, so an old day leaves
    // the file rather than riding along forever.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("stays@example.com")).expect("save token");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    let usage_path = provider_dir.join("usage.json");
    // The window's edge, not a day comfortably outside it: a cutoff off by one would
    // keep every bucket and still pass a 120-day fixture.
    let stale = (chrono::Local::now() - chrono::Duration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let recent = (chrono::Local::now() - chrono::Duration::days(89))
        .format("%Y-%m-%d")
        .to_string();
    fs::write(
        &usage_path,
        json!({
            "goes@example.com": {
                "total_requests": 7,
                "days": {
                    stale.clone(): {"requests": 7, "successes": 7},
                    recent.clone(): {"requests": 1, "successes": 1}
                }
            }
        })
        .to_string(),
    )
    .expect("write usage");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("stays@example.com", None, "deepseek-v4.1-flash");

    let days = persisted(&usage_path)["goes@example.com"]["days"].clone();
    assert!(
        days.get(&stale).is_none(),
        "an out-of-window bucket was carried forever: {days}"
    );
    assert!(
        days.get(&recent).is_some(),
        "the carry-through dropped a bucket inside the window: {days}"
    );
}

/// A Codex manager whose one account refreshes successfully, for the tests that need a
/// Refresh to happen.
fn refreshing_codex_manager(auth_dir: &Path) -> AccountManager {
    let codex_dir = auth_dir.join("codex");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    fs::write(
        codex_dir.join("bob@example.com.json"),
        json!({
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "email": "bob@example.com",
            "type": "codex",
            "expired": "2030-01-01T00:00:00Z",
            "account_uuid": "acct-codex"
        })
        .to_string(),
    )
    .expect("write token");
    let mut manager = AccountManager::new(
        auth_dir.to_path_buf(),
        "codex".parse().unwrap(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(async {
                Ok(TokenData {
                    access_token: "new-access".to_string(),
                    refresh_token: "new-refresh".to_string(),
                    email: "bob@example.com".to_string(),
                    expires_at: "2030-01-01T00:00:00Z".to_string(),
                    account_uuid: "acct-codex".to_string(),
                    provider: "codex".parse().unwrap(),
                    id_token: None,
                    last_refresh_at: None,
                    plan_type: None,
                    project_id: None,
                })
            })
        },
        RefreshPolicy::default(),
    );
    manager.load().expect("load");
    manager
}

#[tokio::test]
async fn last_ok_is_a_served_request_not_a_refresh() {
    // last-ok AC-1: a Refresh proves the refresh token works, not that the account
    // serves; only a served success moves the timestamp.
    let tmp = tempdir().expect("tempdir");
    let mut manager = refreshing_codex_manager(tmp.path());

    assert!(
        manager
            .refresh_account("bob@example.com")
            .await
            .expect("refresh")
    );
    let after_refresh = record(&mut manager, "bob@example.com");
    assert!(
        after_refresh["lastRefreshAt"].is_string(),
        "the refresh has to have happened for this test to mean anything"
    );
    assert!(
        after_refresh["lastSuccessAt"].is_null(),
        "a refresh wrote last ok: {after_refresh}"
    );

    manager.record_success("bob@example.com", None, "gpt-5.6");
    assert!(record(&mut manager, "bob@example.com")["lastSuccessAt"].is_string());
}

#[tokio::test]
async fn last_ok_survives_a_restart() {
    // last-ok AC-2: written with the counters, read back before the account serves.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");
    let served = record(&mut manager, "a@example.com")["lastSuccessAt"].clone();
    assert!(served.is_string());
    assert_eq!(
        persisted(&tmp.path().join("commandcode").join("usage.json"))["a@example.com"]["last_success_at"],
        served
    );

    let mut restarted = never_refresh_manager(tmp.path().to_path_buf());
    restarted.load().expect("load");

    assert_eq!(
        record(&mut restarted, "a@example.com")["lastSuccessAt"],
        served
    );
}

#[tokio::test]
async fn a_removed_credential_keeps_its_last_ok() {
    // last-ok AC-3: the record outlives the credential, and so does when it last served.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("stays@example.com")).expect("save token");
    let token_path = save_token(tmp.path(), &static_token("goes@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_success("goes@example.com", None, "deepseek-v4.1-flash");
    let served = record(&mut manager, "goes@example.com")["lastSuccessAt"].clone();
    assert!(served.is_string());

    fs::remove_file(&token_path).expect("remove the token");
    let mut restarted = never_refresh_manager(tmp.path().to_path_buf());
    restarted.load().expect("load");

    assert_eq!(
        record(&mut restarted, "goes@example.com")["lastSuccessAt"],
        served
    );
}

#[tokio::test]
async fn a_usage_file_without_last_ok_loads_and_gains_it_on_success() {
    // last-ok AC-4: files written before this change carry no field.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save token");
    let usage_path = tmp.path().join("commandcode").join("usage.json");
    fs::write(
        &usage_path,
        json!({"a@example.com": {"total_requests": 3, "total_successes": 3}}).to_string(),
    )
    .expect("write usage");

    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let loaded = record(&mut manager, "a@example.com");
    assert_eq!(loaded["totalSuccesses"], 3, "the old file did not load");
    assert!(loaded["lastSuccessAt"].is_null(), "{loaded}");

    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");
    assert!(persisted(&usage_path)["a@example.com"]["last_success_at"].is_string());
}

// ---------------------------------------------------------------------------
// disable-an-account
// ---------------------------------------------------------------------------

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs_f64()
}

/// A commandcode Pool of `a@example.com` and `b@example.com`, loaded.
fn pool_of_two(auth_dir: &Path) -> AccountManager {
    save_token(auth_dir, &static_token("a@example.com")).expect("save a");
    save_token(auth_dir, &static_token("b@example.com")).expect("save b");
    let mut manager = never_refresh_manager(auth_dir.to_path_buf());
    manager.load().expect("load");
    manager
}

fn pool_dir(auth_dir: &Path) -> PathBuf {
    auth_dir.join("commandcode")
}

/// The emails Rotation hands out over `turns` requests.
fn served(manager: &mut AccountManager, turns: usize) -> Vec<String> {
    (0..turns)
        .filter_map(|_| manager.next_account())
        .map(|account| account.token.email)
        .collect()
}

#[tokio::test]
async fn disable_renames_the_credential_and_rotation_skips_it() {
    // AC-1, AC-11
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");

    assert_eq!(
        manager.disable("a@example.com").expect("disable"),
        ToggleOutcome::Disabled { enabled_left: 1 }
    );

    assert!(!pool_dir(tmp.path()).join("a@example.com.json").exists());
    assert!(
        pool_dir(tmp.path())
            .join("a@example.com.json.disabled")
            .exists()
    );
    assert_eq!(served(&mut manager, 4), ["b@example.com"; 4]);
    let a = record(&mut manager, "a@example.com");
    assert_eq!(a["disabled"], true);
    assert_eq!(a["available"], false);
    assert_eq!(
        a["totalSuccesses"], 1,
        "a disabled account keeps its counters"
    );
    assert!(a["lastSuccessAt"].is_string());
    assert_eq!(record(&mut manager, "b@example.com")["disabled"], false);
}

#[tokio::test]
async fn enable_puts_a_disabled_account_back_in_rotation() {
    // AC-2
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.disable("a@example.com").expect("disable");

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::Enabled { needs_login: false }
    );

    assert!(pool_dir(tmp.path()).join("a@example.com.json").exists());
    assert!(
        !pool_dir(tmp.path())
            .join("a@example.com.json.disabled")
            .exists()
    );
    // Back in the Pool means the next selection orders it with its sibling, and here it
    // wins the tie on the Account key (AC-2), so `b` serves only while `a` cannot.
    assert_eq!(served(&mut manager, 2), ["a@example.com"; 2]);
    manager.record_billing_cooldown("a@example.com", "insufficient credits");
    assert_eq!(served(&mut manager, 2), ["b@example.com"; 2]);
    assert_eq!(record(&mut manager, "a@example.com")["disabled"], false);
}

#[tokio::test]
async fn enable_clears_a_cooldown_and_the_streak() {
    // AC-3
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");
    for _ in 0..4 {
        manager.record_failure("a@example.com", "network", None, None);
    }
    assert_eq!(record(&mut manager, "a@example.com")["available"], false);

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::CooldownCleared { needs_login: false }
    );

    let a = record(&mut manager, "a@example.com");
    assert_eq!(a["available"], true);
    assert_eq!(a["cooldownUntil"], 0.0);
    assert!(served(&mut manager, 2).contains(&"a@example.com".to_string()));
    // The streak is reset: the next failure earns the base second, not 16.
    manager.record_failure("a@example.com", "network", None, None);
    let remaining = record(&mut manager, "a@example.com")["cooldownUntil"]
        .as_f64()
        .expect("cooldownUntil")
        - unix_now();
    assert!(remaining <= 1.0, "streak survived enable: {remaining}s");
}

#[tokio::test]
async fn toggling_into_the_state_already_held_touches_nothing() {
    // AC-4
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::AlreadyAvailable
    );
    manager.disable("a@example.com").expect("disable");
    assert_eq!(
        manager.disable("a@example.com").expect("disable again"),
        ToggleOutcome::AlreadyDisabled
    );
    assert!(
        pool_dir(tmp.path())
            .join("a@example.com.json.disabled")
            .exists()
    );
    assert!(!pool_dir(tmp.path()).join("a@example.com.json").exists());
}

#[tokio::test]
async fn enable_cannot_repair_a_reauth() {
    // AC-5: the cooldown clears, and the outcome says a login is still owed.
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_refresh_exhausted("a@example.com", "invalid_grant");
    assert_eq!(record(&mut manager, "a@example.com")["available"], false);

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::CooldownCleared { needs_login: true }
    );
    assert_eq!(record(&mut manager, "a@example.com")["available"], true);
}

#[tokio::test]
async fn enabling_a_disabled_reauth_account_still_owes_a_login() {
    // AC-5: the rename back does not repair the refresh token.
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_refresh_exhausted("a@example.com", "invalid_grant");
    manager.disable("a@example.com").expect("disable");

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::Enabled { needs_login: true }
    );
}

#[tokio::test]
async fn a_lone_reauth_account_has_no_cooldown_to_clear() {
    // AC-5 with ADR-0027: a Pool of one earns no Cooldown, so there is nothing to
    // clear, and the outcome must not claim otherwise.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("a@example.com")).expect("save a");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    manager.record_refresh_exhausted("a@example.com", "invalid_grant");
    assert_eq!(record(&mut manager, "a@example.com")["cooldownUntil"], 0.0);

    assert_eq!(
        manager.enable("a@example.com").expect("enable"),
        ToggleOutcome::NeedsLogin
    );
}

#[tokio::test]
async fn a_record_without_a_credential_cannot_be_toggled() {
    // AC-5
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");
    fs::remove_file(pool_dir(tmp.path()).join("a@example.com.json")).expect("remove");
    let mut manager = {
        drop(manager);
        let mut restarted = never_refresh_manager(tmp.path().to_path_buf());
        restarted.load().expect("load");
        restarted
    };

    assert!(manager.holds("a@example.com"));
    assert!(matches!(
        manager.enable("a@example.com"),
        Err(ToggleError::NoCredential)
    ));
    assert!(matches!(
        manager.disable("a@example.com"),
        Err(ToggleError::NoCredential)
    ));
    assert!(!manager.holds("nobody@example.com"));
    assert!(matches!(
        manager.disable("nobody@example.com"),
        Err(ToggleError::NotFound)
    ));
}

#[tokio::test]
async fn disabling_the_last_enabled_account_reports_none_left() {
    // AC-7
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.disable("a@example.com").expect("disable a");

    assert_eq!(
        manager.disable("b@example.com").expect("disable b"),
        ToggleOutcome::Disabled { enabled_left: 0 }
    );
    assert!(manager.next_account().is_none());
    assert_eq!(manager.account_count(), 0, "the serving count");
    assert_eq!(manager.snapshots().len(), 2, "both still listed");
}

#[tokio::test]
async fn disabled_survives_a_restart() {
    // AC-8
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.disable("a@example.com").expect("disable");
    drop(manager);

    let mut restarted = never_refresh_manager(tmp.path().to_path_buf());
    restarted.load().expect("load");

    assert_eq!(record(&mut restarted, "a@example.com")["disabled"], true);
    assert_eq!(served(&mut restarted, 4), ["b@example.com"; 4]);
}

#[tokio::test]
async fn a_fresh_login_enables_a_disabled_account() {
    // AC-9: login writes `<id>.json` through save_token, which drops the twin.
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.disable("a@example.com").expect("disable");

    save_token(tmp.path(), &static_token("a@example.com")).expect("login");

    assert!(
        !pool_dir(tmp.path())
            .join("a@example.com.json.disabled")
            .exists()
    );
    manager.reload().expect("reload");
    assert_eq!(record(&mut manager, "a@example.com")["disabled"], false);
    // The login put it back in the Pool, ordered with its sibling and ahead of it on the
    // Account key (AC-2); only a Cooldown moves the request to `b`.
    assert_eq!(served(&mut manager, 2), ["a@example.com"; 2]);
    manager.record_billing_cooldown("a@example.com", "insufficient credits");
    assert_eq!(served(&mut manager, 2), ["b@example.com"; 2]);
}

#[tokio::test]
async fn reload_reconciles_the_pool_with_its_directory() {
    // AC-10
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("c@example.com")).expect("save c");
    let mut manager = pool_of_two(tmp.path());
    manager.record_success("b@example.com", None, "deepseek-v4.1-flash");
    let dir = pool_dir(tmp.path());

    // By hand: a is renamed to disabled, b's credential is deleted outright.
    fs::rename(
        dir.join("a@example.com.json"),
        dir.join("a@example.com.json.disabled"),
    )
    .expect("rename a");
    fs::remove_file(dir.join("b@example.com.json")).expect("remove b");
    manager.reload().expect("reload");

    assert_eq!(record(&mut manager, "a@example.com")["disabled"], true);
    let b = record(&mut manager, "b@example.com");
    assert_eq!(b["disabled"], false, "a removed credential is not Disabled");
    assert_eq!(b["available"], false);
    assert_eq!(
        b["totalSuccesses"], 1,
        "the removed record kept its counters"
    );
    assert_eq!(served(&mut manager, 4), ["c@example.com"; 4]);
    assert!(matches!(
        manager.enable("b@example.com"),
        Err(ToggleError::NoCredential)
    ));
    // The record is carried in the file, not only in memory.
    manager.record_success("c@example.com", None, "deepseek-v4.1-flash");
    assert_eq!(
        persisted(&dir.join("usage.json"))["b@example.com"]["total_successes"],
        1
    );
}

#[tokio::test]
async fn one_enabled_account_beside_disabled_ones_earns_no_cooldown() {
    // AC-12 (ADR-0027)
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.disable("b@example.com").expect("disable b");

    manager.record_failure("a@example.com", "network", None, None);

    assert_eq!(record(&mut manager, "a@example.com")["cooldownUntil"], 0.0);
    assert_eq!(served(&mut manager, 1), ["a@example.com"]);
}

#[tokio::test]
async fn a_refresh_cannot_recreate_a_disabled_credential() {
    // AC-13
    let tmp = tempdir().expect("tempdir");
    let mut manager = refreshing_codex_manager(tmp.path());
    manager.disable("bob@example.com").expect("disable");

    let _ = manager.refresh_account("bob@example.com").await;

    let dir = tmp.path().join("codex");
    assert!(
        !dir.join("bob@example.com.json").exists(),
        "refresh re-enabled it"
    );
    assert!(dir.join("bob@example.com.json.disabled").exists());
}

#[tokio::test]
async fn a_request_in_flight_on_a_disabled_account_is_still_counted() {
    // AC-1: in flight completes, and its outcome is booked.
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    let held = manager.account_for("conversation").expect_account();
    manager.disable(&held).expect("disable");

    manager.record_success(&held, None, "deepseek-v4.1-flash");

    assert_eq!(record(&mut manager, &held)["totalSuccesses"], 1);
    // And the conversation's affinity falls through to the sibling.
    let next = manager.account_for("conversation").expect_account();
    assert_ne!(next, held);
}

#[test]
fn in_flight_outcomes_survive_credential_removal_on_reload() {
    let tmp = tempdir().expect("tempdir");
    let token = static_token("k@example.com");
    let path = save_token(tmp.path(), &token).expect("save token");
    let usage_path = pool_dir(tmp.path()).join("usage.json");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");
    let served = manager.account_for("served").expect_account();
    let failed = manager.account_for("failed").expect_account();
    let refused = manager.account_for("refused").expect_account();
    fs::remove_file(&path).expect("remove token");
    manager.reload().expect("reload without credential");
    assert!(manager.account(&served).is_none());
    assert_eq!(record(&mut manager, &served)["totalRequests"], 0);

    let usage = UsageData {
        input_tokens: 33,
        output_tokens: 120,
        cache_creation_input_tokens: 7,
        cache_creation_1h_input_tokens: 5,
        cache_read_input_tokens: 4,
        reasoning_output_tokens: 13,
    };
    manager.record_success(&served, Some(&usage), "model-a");
    let after_success = persisted(&usage_path);
    manager.record_failure(&failed, "upstream", Some("boom"), None);
    let after_failure = persisted(&usage_path);
    manager.record_refusal(&refused);

    let removed = record(&mut manager, &served);
    assert_eq!(removed["totalRequests"], 3);
    assert_eq!(removed["totalSuccesses"], 1);
    assert_eq!(removed["totalFailures"], 2);
    assert_eq!(after_success[&served]["total_requests"], 1);
    assert_eq!(after_failure[&failed]["total_requests"], 2);
    assert!(removed["lastSuccessAt"].is_string());
    assert_eq!(removed["totalInputTokens"], 33);
    assert_eq!(removed["totalOutputTokens"], 120);
    assert_eq!(removed["totalCacheCreationInputTokens"], 7);
    assert_eq!(removed["totalCacheCreation1hInputTokens"], 5);
    assert_eq!(removed["totalCacheReadInputTokens"], 4);
    assert_eq!(removed["totalReasoningOutputTokens"], 13);
    let day = &removed["days"][0];
    assert_eq!(day["requests"], 3);
    assert_eq!(day["successes"], 1);
    assert_eq!(day["failures"], 2);
    assert_eq!(day["inputTokens"], 33);
    let model = &removed["models"][0];
    assert_eq!(model["model"], "model-a");
    assert_eq!(model["successes"], 1);
    assert_eq!(model["outputTokens"], 120);
    assert_eq!(removed["available"], false);
    assert_eq!(removed["failureCount"], 0);
    assert_eq!(removed["cooldownUntil"], 0.0);
    assert!(removed["lastError"].is_null());
    assert!(removed["lastFailureAt"].is_null());
    assert!(manager.account_for("served").account.is_none());
    assert!(!path.exists());

    let mut rebuilt = never_refresh_manager(tmp.path().to_path_buf());
    rebuilt.load().expect("restart without credential");
    assert_eq!(record(&mut rebuilt, &served), removed);
    save_token(tmp.path(), &token).expect("re-add token");
    rebuilt.reload().expect("reload with credential");
    assert_eq!(rebuilt.account_for("next").expect_account(), served);
    rebuilt.record_success(&served, Some(&usage), "model-a");
    let resumed = record(&mut rebuilt, &served);
    assert_eq!(resumed["totalRequests"], 4);
    assert_eq!(resumed["totalInputTokens"], 66);
    assert_eq!(resumed["models"][0]["successes"], 2);
}

trait ExpectAccount {
    fn expect_account(self) -> String;
}

impl ExpectAccount for pengepul::accounts::AccountResult {
    fn expect_account(self) -> String {
        self.account.expect("an account").token.email
    }
}

// ---------------------------------------------------------------------------
// cli-hardening: a retry hint lengthens a Cooldown, never shortens one
// ---------------------------------------------------------------------------

const AN_HOUR: std::time::Duration = std::time::Duration::from_hours(1);

fn cooldown_left(manager: &mut AccountManager, email: &str) -> f64 {
    record(manager, email)["cooldownUntil"]
        .as_f64()
        .expect("cooldownUntil")
        - unix_now()
}

#[tokio::test]
async fn a_retry_hint_never_shortens_a_cooldown() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());

    // Three failures walk the backoff to 4 s, so the fourth earns 8 s, and a 2 s hint is
    // shorter than that.
    for _ in 0..3 {
        manager.record_failure("a@example.com", "rate_limit", None, None);
    }
    manager.record_failure(
        "a@example.com",
        "rate_limit",
        None,
        Some(std::time::Duration::from_secs(2)),
    );
    let left = cooldown_left(&mut manager, "a@example.com");
    assert!(
        (7.5..=8.0).contains(&left),
        "a short hint cut the 8 s backoff to {left}s"
    );
    // And a hint longer than the backoff is the one that holds.
    manager.record_failure(
        "a@example.com",
        "rate_limit",
        None,
        Some(std::time::Duration::from_mins(1)),
    );
    let left = cooldown_left(&mut manager, "a@example.com");
    assert!(
        (59.5..=60.0).contains(&left),
        "a 60 s hint over a 16 s backoff cooled {left}s"
    );
    assert_eq!(
        record(&mut manager, "a@example.com")["lastError"],
        "rate_limit"
    );

    // A Reauth's day is longer than any hint an hour long.
    manager.record_refresh_exhausted("a@example.com", "invalid_grant");
    manager.record_failure("a@example.com", "rate_limit", None, Some(AN_HOUR));
    let left = cooldown_left(&mut manager, "a@example.com");
    assert!(
        (86_390.0..=86_400.0).contains(&left),
        "an hour's hint cut the reauth cooldown to {left}s"
    );
    assert_eq!(
        record(&mut manager, "a@example.com")["lastError"],
        "refresh token invalid_grant; re-run login for commandcode",
        "a hint that set no cooldown rewrote the reason for the one in place"
    );
}

#[tokio::test]
async fn a_pool_of_one_earns_no_cooldown_from_a_retry_hint() {
    // ADR-0027 with a hint: the vendor asked for an hour, and a Pool of one still has no
    // sibling to hand the next request to.
    let tmp = tempdir().expect("tempdir");
    save_token(tmp.path(), &static_token("solo@example.com")).expect("save token");
    let mut manager = never_refresh_manager(tmp.path().to_path_buf());
    manager.load().expect("load");

    manager.record_failure("solo@example.com", "rate_limit", None, Some(AN_HOUR));

    let snapshot = record(&mut manager, "solo@example.com");
    assert_eq!(snapshot["available"], true);
    assert_eq!(snapshot["cooldownUntil"], 0.0);
    assert_eq!(snapshot["lastError"], "rate_limit");

    // One sibling and the same hint cools it for the hour it names.
    add_sibling(tmp.path(), "zz-sibling@example.com");
    manager.reload().expect("reach two accounts");
    manager.record_failure("solo@example.com", "rate_limit", None, Some(AN_HOUR));
    let left = cooldown_left(&mut manager, "solo@example.com");
    assert!(
        (3_599.0..=3_600.0).contains(&left),
        "an hour's hint cooled a Pool of two for {left}s"
    );
}

#[tokio::test]
async fn a_retry_hint_that_outlasts_a_reauth_keeps_the_reauth_reason() {
    // A day-long hint landing after a Reauth began ends later than the Reauth does, so it is the
    // longer Cooldown and holds. The account still needs a login, and `lastError` is where the
    // operator reads that (CONTEXT.md, Reauth).
    let tmp = tempdir().expect("tempdir");
    let mut manager = pool_of_two(tmp.path());
    manager.record_refresh_exhausted("a@example.com", "invalid_grant");
    let reauth_until = record(&mut manager, "a@example.com")["cooldownUntil"]
        .as_f64()
        .expect("cooldownUntil");
    // Let the clock move, so a wait that ends later than the Reauth's is visibly later.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let day_long = Some(std::time::Duration::from_hours(48));
    manager.record_failure("a@example.com", "rate_limit", Some("429"), day_long);
    manager.record_failure("b@example.com", "rate_limit", Some("429"), day_long);

    let reauthed = record(&mut manager, "a@example.com");
    let lengthened = reauthed["cooldownUntil"].as_f64().expect("cooldownUntil") - reauth_until;
    assert!(
        lengthened >= 0.05,
        "the hint did not outlast the Reauth: {lengthened}s later"
    );
    assert_eq!(
        reauthed["lastError"], "refresh token invalid_grant; re-run login for commandcode",
        "a hint that outlasted the Reauth hid the login it still needs"
    );
    // The same hint on an account not in Reauth writes its own reason.
    assert_eq!(
        record(&mut manager, "b@example.com")["lastError"],
        "rate_limit: 429"
    );

    // And once the Reauth's wait is cleared, a failure writes its own reason again: the
    // reason is kept only while the Reauth's Cooldown runs.
    manager.enable("a@example.com").expect("enable");
    manager.record_failure("a@example.com", "server", Some("500"), None);
    assert_eq!(
        record(&mut manager, "a@example.com")["lastError"],
        "server: 500"
    );
}

// ---------------------------------------------------------------------------
// Priority: the selection order inside one Pool (account-priority)
// ---------------------------------------------------------------------------

/// A loaded `commandcode` Pool holding `emails` and rotating by Priority, with `priorities`
/// keyed by Account key.
fn priority_pool(auth_dir: &Path, emails: &[&str], priorities: &[(&str, i64)]) -> AccountManager {
    loaded_pool(auth_dir, emails, priorities, RotationMode::Priority)
}

/// A loaded `commandcode` Pool holding `emails`, built with `rotation` and with `priorities`
/// keyed by Account key. Every one of them is a static key, so no refresh callback ever runs.
fn loaded_pool(
    auth_dir: &Path,
    emails: &[&str],
    priorities: &[(&str, i64)],
    rotation: RotationMode,
) -> AccountManager {
    for email in emails {
        save_token(auth_dir, &static_token(email)).expect("save token");
    }
    let mut manager = AccountManager::new(
        auth_dir.to_path_buf(),
        ProviderId::generic("commandcode"),
        priorities
            .iter()
            .map(|(email, priority)| ((*email).to_string(), *priority))
            .collect(),
        rotation,
        |_refresh_token| Box::pin(async { anyhow::bail!("static keys do not refresh") }),
        RefreshPolicy {
            kind: RefreshPolicyKind::Never,
            seconds: 0,
        },
    );
    manager.load().expect("load");
    manager
}

/// A vendor reading of the weekly window only: the number every Priority tie is broken on.
fn weekly(observed_at: &str, resets_at: i64) -> QuotaSnapshot {
    QuotaSnapshot {
        source: "headers".to_string(),
        observed_at: observed_at.to_string(),
        representative: Some("seven_day".to_string()),
        windows: std::collections::BTreeMap::from([(
            "week".to_string(),
            QuotaWindow {
                used_pct: 10.0,
                resets_at: Some(resets_at),
                status: Some("allowed".to_string()),
            },
        )]),
    }
}

#[allow(clippy::cast_possible_truncation)]
fn in_days(days: i64) -> i64 {
    let now = unix_now() as i64;
    now + days * 86_400
}

#[tokio::test]
async fn a_new_conversation_takes_the_smallest_priority() {
    // AC-2, AC-6. Nothing else is configured, so the order alone decides: the account the
    // config leaves out holds Priority 0, and 1 is below it.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    assert_eq!(served(&mut manager, 3), ["a@example.com"; 3]);

    // Smaller is preferred, not larger: a negative number outranks the default.
    let tmp = tempdir().expect("tempdir");
    let mut promoted = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", -1)],
    );
    assert_eq!(served(&mut promoted, 3), ["b@example.com"; 3]);
}

#[tokio::test]
async fn the_priority_outranks_the_weekly_reset() {
    // AC-2's order has two keys, and a fixture where both point at the same Account proves
    // neither. Here they disagree: `b` refreshes tomorrow and `a` in five days, and the
    // smaller Priority still wins. Swapping `prefer`'s first two comparisons fails this.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(5)));
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(1)));

    assert_eq!(served(&mut manager, 3), ["a@example.com"; 3]);
}

#[tokio::test]
async fn within_one_priority_the_soonest_weekly_reset_serves_first() {
    // AC-2. Both accounts sit in the same tier, so the vendor's own weekly reset decides.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("a@example.com", 1), ("b@example.com", 1)],
    );
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(5)));
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(1)));

    assert_eq!(served(&mut manager, 3), ["b@example.com"; 3]);

    // A reset that has already rolled says nothing about the next one, so it sorts as an
    // account with no weekly reading at all: behind the tier-mate that has a live one.
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(-1)));
    assert_eq!(served(&mut manager, 2), ["b@example.com"; 2]);
}

#[tokio::test]
async fn an_account_with_no_weekly_reading_sorts_last_within_its_tier() {
    // AC-2. No quota data is not a reason to prefer an account, and it is not a reason to
    // skip it either — it only loses the tie.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("a@example.com", 1), ("b@example.com", 1)],
    );
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(4)));

    assert_eq!(served(&mut manager, 3), ["b@example.com"; 3]);
}

#[tokio::test]
async fn a_tie_on_priority_and_reset_breaks_by_account_key() {
    // AC-2. Deterministic, not a cursor: the same Pool answers the same account every time.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(tmp.path(), &["b@example.com", "a@example.com"], &[]);
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(3)));
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(3)));

    assert_eq!(served(&mut manager, 3), ["a@example.com"; 3]);
}

#[tokio::test]
async fn near_exhausted_quota_never_moves_a_request_to_a_lower_priority() {
    // AC-3. Quota is a display figure, not a selection input: only an Account that cannot
    // serve drops the request a tier.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    manager.record_quota(
        "a@example.com",
        QuotaSnapshot {
            source: "headers".to_string(),
            observed_at: "2026-10-28T09:00:00Z".to_string(),
            representative: Some("seven_day".to_string()),
            windows: std::collections::BTreeMap::from([(
                "week".to_string(),
                QuotaWindow {
                    used_pct: 100.0,
                    resets_at: Some(in_days(6)),
                    status: Some("rejected".to_string()),
                },
            )]),
        },
    );

    assert_eq!(served(&mut manager, 3), ["a@example.com"; 3]);
}

#[tokio::test]
async fn a_disabled_or_credential_less_account_is_never_handed_work_whatever_its_priority() {
    // AC-3: Disabled and "unavailable" are the other two states that cannot serve, and a
    // Priority is not a way back in. A Disabled Account keeps its record and its number, and
    // a record whose credential was deleted keeps both too (ADR-0026).
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "z@example.com"],
        &[("a@example.com", -1), ("z@example.com", 5)],
    );
    manager
        .disable("a@example.com")
        .expect("disable the preferred account");
    assert_eq!(served(&mut manager, 2), ["z@example.com"; 2]);
    assert_eq!(record(&mut manager, "a@example.com")["priority"], -1);

    // A record with no credential at all, ranked better than anything that can serve.
    let tmp = tempdir().expect("tempdir");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    fs::write(
        provider_dir.join("usage.json"),
        json!({"gone@example.com": {"total_requests": 3, "total_successes": 3}}).to_string(),
    )
    .expect("write usage");
    let mut manager = priority_pool(
        tmp.path(),
        &["z@example.com"],
        &[("gone@example.com", -100), ("z@example.com", 5)],
    );

    assert_eq!(served(&mut manager, 2), ["z@example.com"; 2]);
    let gone = record(&mut manager, "gone@example.com");
    assert_eq!(gone["available"], false);
    assert_eq!(gone["priority"], -100);
    assert_eq!(gone["prioritySource"], "config");
}

#[tokio::test]
async fn a_cooling_or_disabled_account_hands_the_request_to_the_next_priority() {
    // AC-3. Cooldown and Disabled are the two states that drop a tier.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    manager.record_billing_cooldown("a@example.com", "insufficient credits");
    assert_eq!(served(&mut manager, 2), ["b@example.com"; 2]);

    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    manager.disable("a@example.com").expect("disable");
    assert_eq!(served(&mut manager, 2), ["b@example.com"; 2]);
}

#[tokio::test]
async fn a_sticky_conversation_stays_put_when_a_higher_priority_account_recovers() {
    // AC-4. Cache affinity outranks Priority: the conversation keeps its Account while that
    // Account can serve, even after the preferred one is back.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 1)],
    );
    manager.record_billing_cooldown("a@example.com", "insufficient credits");
    let first = manager.account_for("conversation-a");
    assert_eq!(
        first.account.as_ref().expect("an account").token.email,
        "b@example.com"
    );

    // `a` recovers. New work goes to it; the conversation already on `b` does not move.
    manager.enable("a@example.com").expect("recover");
    let sticky = manager.account_for("conversation-a");
    assert_eq!(sticky.affinity.as_str(), "honored");
    assert_eq!(
        sticky.account.as_ref().expect("an account").token.email,
        "b@example.com"
    );
    let fresh = manager.account_for("conversation-b");
    assert_eq!(
        fresh.account.as_ref().expect("an account").token.email,
        "a@example.com"
    );
}

#[tokio::test]
async fn the_soonest_reset_decides_new_conversations_not_the_round_robin_cursor() {
    // AC-6. With no Priority configured anywhere, the AC-2 order decides: every new
    // conversation starts on the soonest-resetting Account instead of walking the Pool.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(tmp.path(), &["a@example.com", "b@example.com"], &[]);
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(5)));
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(2)));

    let conversations = (0..4)
        .map(|turn| {
            manager
                .account_for(&format!("conversation-{turn}"))
                .account
                .expect("an account")
                .token
                .email
        })
        .collect::<Vec<_>>();
    assert_eq!(conversations, ["b@example.com"; 4]);
}

#[tokio::test]
async fn the_payload_names_each_accounts_effective_priority_and_where_it_came_from() {
    // AC-7. The payload is what the CLI and the tray both read, so the effective number and
    // its source are one field pair on every record.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 2)],
    );

    let configured = record(&mut manager, "b@example.com");
    assert_eq!(configured["priority"], 2);
    assert_eq!(configured["prioritySource"], "config");

    let defaulted = record(&mut manager, "a@example.com");
    assert_eq!(defaulted["priority"], 0);
    assert_eq!(defaulted["prioritySource"], "default");
}

#[tokio::test]
async fn a_record_without_a_credential_carries_the_same_priority_pair() {
    // ADR-0026: a removed credential leaves an Account of the Pool. It is listed with the
    // one shape every record has, so its Priority is resolved the same way.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["a@example.com", "b@example.com"],
        &[("b@example.com", 2)],
    );
    fs::remove_file(tmp.path().join("commandcode").join("b@example.com.json"))
        .expect("remove credential");
    manager.reload().expect("reload");

    let removed = record(&mut manager, "b@example.com");
    assert_eq!(removed["available"], false);
    assert_eq!(removed["priority"], 2);
    assert_eq!(removed["prioritySource"], "config");
}

#[tokio::test]
async fn an_unknown_priority_key_is_reported_and_the_pool_still_loads() {
    // AC-1. A typo in the config must not stop the relay, and it must not be silent either.
    let tmp = tempdir().expect("tempdir");
    let manager = priority_pool(
        tmp.path(),
        &["a@example.com"],
        &[("a@example.com", 1), ("ghost@example.com", 2)],
    );

    assert_eq!(
        manager.unknown_priorities(),
        vec!["ghost@example.com".to_string()]
    );
    assert_eq!(manager.account_count(), 1);
    let mut manager = manager;
    assert_eq!(record(&mut manager, "a@example.com")["priority"], 1);
}

#[tokio::test]
async fn the_demo_pool_lands_on_the_soonest_reset_tier_then_holds_its_sticky_conversation() {
    // The spec's demo fixture: Priorities 1, 1, 2 and different weekly resets.
    let tmp = tempdir().expect("tempdir");
    let mut manager = priority_pool(
        tmp.path(),
        &["p@example.com", "q@example.com", "r@example.com"],
        &[
            ("p@example.com", 1),
            ("q@example.com", 1),
            ("r@example.com", 2),
        ],
    );
    manager.record_quota("p@example.com", weekly("2026-10-28T09:00:00Z", in_days(5)));
    manager.record_quota("q@example.com", weekly("2026-10-28T09:00:00Z", in_days(1)));
    manager.record_quota("r@example.com", weekly("2026-10-28T09:00:00Z", in_days(3)));

    // A new conversation lands on the soonest-resetting Priority-1 account.
    assert_eq!(served(&mut manager, 2), ["q@example.com"; 2]);

    // With `q` cooling, the conversation pins to `p`; once `q` recovers the conversation
    // stays on `p` while new conversations go back to `q`.
    manager.record_billing_cooldown("q@example.com", "insufficient credits");
    let sticky = manager.account_for("sticky");
    assert_eq!(
        sticky.account.as_ref().expect("an account").token.email,
        "p@example.com"
    );
    manager.enable("q@example.com").expect("recover");
    assert_eq!(
        manager.account_for("sticky").affinity.as_str(),
        "honored",
        "the sticky conversation moved off its account after the preferred one recovered"
    );
    assert_eq!(
        manager
            .account_for("sticky")
            .account
            .expect("an account")
            .token
            .email,
        "p@example.com"
    );

    // Only while both Priority-1 accounts are cooling does traffic reach Priority 2.
    manager.record_billing_cooldown("p@example.com", "insufficient credits");
    manager.record_billing_cooldown("q@example.com", "insufficient credits");
    assert_eq!(served(&mut manager, 2), ["r@example.com"; 2]);
}

// ---------------------------------------------------------------------------
// Round-robin: new conversations in turn, reading no Priority (round-robin-rotation)
// ---------------------------------------------------------------------------

/// A loaded `commandcode` Pool holding `emails` and set to round-robin, with `priorities` that
/// the Pool keeps and must not read.
fn round_robin_pool(
    auth_dir: &Path,
    emails: &[&str],
    priorities: &[(&str, i64)],
) -> AccountManager {
    loaded_pool(auth_dir, emails, priorities, RotationMode::RoundRobin)
}

/// The Accounts `count` new conversations land on, each under a key no conversation of the
/// Pool used before.
fn placed(manager: &mut AccountManager, prefix: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|turn| {
            manager
                .account_for(&format!("{prefix}-{turn}"))
                .account
                .expect("an account")
                .token
                .email
        })
        .collect()
}

#[tokio::test]
async fn round_robin_hands_new_conversations_out_in_account_key_order_reading_no_priority() {
    // AC-2. Every Priority input points elsewhere: `c` holds the smallest Priority and `b` the
    // soonest weekly reset, so by Priority all six would go to `c`. And `a`, disabled and
    // enabled again, rejoins the rotation order at its end: the turn follows the Account key,
    // not the order Accounts joined in.
    let tmp = tempdir().expect("tempdir");
    let mut manager = round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[("c@example.com", -5), ("b@example.com", 3)],
    );
    manager.disable("a@example.com").expect("disable");
    manager.enable("a@example.com").expect("enable");
    manager.record_quota("a@example.com", weekly("2026-10-28T09:00:00Z", in_days(6)));
    manager.record_quota("b@example.com", weekly("2026-10-28T09:00:00Z", in_days(1)));

    assert_eq!(manager.rotation(), RotationMode::RoundRobin);
    assert_eq!(
        placed(&mut manager, "new", 6),
        [
            "a@example.com",
            "b@example.com",
            "c@example.com",
            "a@example.com",
            "b@example.com",
            "c@example.com"
        ]
    );
}

#[tokio::test]
async fn a_sticky_conversation_keeps_its_account_and_takes_no_turn() {
    // AC-3. Turns of a conversation that holds its Account are not placements. `sticky` holds
    // `a` and `other` took `b`, so the cursor stands on `b`; `sticky`'s next turns move
    // nothing, and the next new conversations go to `c` and then `a`.
    let tmp = tempdir().expect("tempdir");
    let mut manager = round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[],
    );
    let first = manager.account_for("sticky");
    assert_eq!(
        first.account.expect("an account").token.email,
        "a@example.com"
    );
    let other = manager.account_for("other");
    assert_eq!(
        other.account.expect("an account").token.email,
        "b@example.com"
    );
    for _ in 0..2 {
        let again = manager.account_for("sticky");
        assert_eq!(again.affinity.as_str(), "honored");
        assert_eq!(
            again.account.expect("an account").token.email,
            "a@example.com"
        );
    }

    assert_eq!(
        placed(&mut manager, "fresh", 2),
        ["c@example.com", "a@example.com"]
    );
}

#[tokio::test]
async fn the_turn_passes_over_accounts_that_cannot_serve() {
    // AC-4. `b` is cooling, `c` is Disabled and `bb` is a record whose credential is gone
    // (ADR-0026), so only `a` and `d` take turns, until `b` recovers and rejoins after `a`.
    let tmp = tempdir().expect("tempdir");
    let provider_dir = tmp.path().join("commandcode");
    fs::create_dir_all(&provider_dir).expect("provider dir");
    fs::write(
        provider_dir.join("usage.json"),
        json!({"bb@example.com": {"total_requests": 3, "total_successes": 3}}).to_string(),
    )
    .expect("write usage");
    let mut manager = round_robin_pool(
        tmp.path(),
        &[
            "a@example.com",
            "b@example.com",
            "c@example.com",
            "d@example.com",
        ],
        &[],
    );
    manager.record_billing_cooldown("b@example.com", "insufficient credits");
    manager.disable("c@example.com").expect("disable");

    assert_eq!(
        placed(&mut manager, "new", 4),
        [
            "a@example.com",
            "d@example.com",
            "a@example.com",
            "d@example.com"
        ]
    );

    manager.enable("b@example.com").expect("clear the cooldown");
    assert_eq!(
        placed(&mut manager, "after", 2),
        ["a@example.com", "b@example.com"]
    );
}

#[tokio::test]
async fn failover_takes_the_next_turn_and_the_conversation_moves_with_it() {
    // AC-5. `x` holds `a` and `y` holds `b`, so the cursor stands on `b`. When `a` fails,
    // `x` is placed again by the cursor (on `c`, not on the Account after `a`), its affinity
    // moves there, and the move is a turn: the next new conversation wraps to `a`.
    let tmp = tempdir().expect("tempdir");
    let mut manager = round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[],
    );
    assert_eq!(
        manager.account_for("x").account.expect("x").token.email,
        "a@example.com"
    );
    assert_eq!(
        manager.account_for("y").account.expect("y").token.email,
        "b@example.com"
    );

    manager.record_failure("a@example.com", "upstream", Some("503"), None);
    let moved = manager.account_for("x");
    assert_eq!(moved.affinity.as_str(), "rotation");
    assert_eq!(moved.account.expect("x again").token.email, "c@example.com");

    // `a` recovers; `x` stays where Failover put it.
    manager.record_success("a@example.com", None, "deepseek-v4.1-flash");
    let sticky = manager.account_for("x");
    assert_eq!(sticky.affinity.as_str(), "honored");
    assert_eq!(
        sticky.account.expect("x sticky").token.email,
        "c@example.com"
    );

    assert_eq!(placed(&mut manager, "z", 1), ["a@example.com"]);
}

#[tokio::test]
async fn a_rebuilt_pool_starts_its_turn_at_the_first_key() {
    // AC-6. Nothing persists the cursor: a restart begins at the first Account key, wherever
    // the last process left off.
    let tmp = tempdir().expect("tempdir");
    let mut manager = round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[],
    );
    assert_eq!(
        placed(&mut manager, "before", 2),
        ["a@example.com", "b@example.com"]
    );

    let mut rebuilt = round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[],
    );
    assert_eq!(placed(&mut rebuilt, "after", 1), ["a@example.com"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_new_conversations_each_take_a_turn_of_their_own() {
    // AC-6. Placements race through the Pool's lock the way requests do, and each one moves
    // the cursor once: nine new conversations on three Accounts land three on each.
    let tmp = tempdir().expect("tempdir");
    let manager = Arc::new(tokio::sync::Mutex::new(round_robin_pool(
        tmp.path(),
        &["a@example.com", "b@example.com", "c@example.com"],
        &[],
    )));
    let placements = (0..9).map(|turn| {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move {
            manager
                .lock()
                .await
                .account_for(&format!("concurrent-{turn}"))
                .account
                .expect("an account")
                .token
                .email
        })
    });
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for placement in placements.collect::<Vec<_>>() {
        *counts
            .entry(placement.await.expect("placement task"))
            .or_default() += 1;
    }

    assert_eq!(
        counts,
        std::collections::BTreeMap::from([
            ("a@example.com".to_string(), 3),
            ("b@example.com".to_string(), 3),
            ("c@example.com".to_string(), 3),
        ])
    );
}

/// AC-7 / F13: an antigravity Refresh does not rediscover the project, so the
/// one stored at login is kept — in memory and on disk.
#[tokio::test]
async fn an_antigravity_refresh_keeps_the_stored_project() {
    let tmp = tempdir().expect("tempdir");
    save_token(
        tmp.path(),
        &TokenData {
            access_token: "old-access".to_string(),
            refresh_token: "old-refresh".to_string(),
            email: "operator@example.com".to_string(),
            expires_at: "2000-01-01T00:00:00Z".to_string(),
            account_uuid: "google-id".to_string(),
            provider: ProviderId::antigravity(),
            id_token: None,
            last_refresh_at: None,
            plan_type: Some("g1-pro-tier".to_string()),
            project_id: Some("cloud-code-project".to_string()),
        },
    )
    .expect("save");
    let mut manager = AccountManager::new(
        tmp.path().to_path_buf(),
        ProviderId::antigravity(),
        std::collections::BTreeMap::new(),
        RotationMode::Priority,
        |_refresh_token| {
            Box::pin(async {
                // What `refresh_antigravity_tokens` returns: no identity, no project.
                Ok(TokenData {
                    access_token: "new-access".to_string(),
                    refresh_token: "old-refresh".to_string(),
                    email: String::new(),
                    expires_at: "2030-01-01T00:00:00Z".to_string(),
                    account_uuid: String::new(),
                    provider: ProviderId::antigravity(),
                    id_token: None,
                    last_refresh_at: None,
                    plan_type: None,
                    project_id: None,
                })
            })
        },
        RefreshPolicy {
            kind: RefreshPolicyKind::ExpiresLead,
            seconds: 300,
        },
    );
    manager.load().expect("load");
    assert!(
        manager
            .refresh_account("operator@example.com")
            .await
            .expect("refresh")
    );
    let account = manager.account("operator@example.com").expect("account");
    assert_eq!(account.token.access_token, "new-access");
    assert_eq!(
        account.token.project_id.as_deref(),
        Some("cloud-code-project")
    );
    assert_eq!(account.token.plan_type.as_deref(), Some("g1-pro-tier"));
    let on_disk = pengepul::tokens::load_all_tokens(tmp.path(), Some(&ProviderId::antigravity()))
        .expect("load");
    assert_eq!(on_disk[0].project_id.as_deref(), Some("cloud-code-project"));
}

#[test]
fn codex_quota_never_changes_priority_ties() {
    let tmp = tempdir().unwrap();
    let mut manager = refreshing_codex_manager(tmp.path());
    add_codex_sibling(tmp.path(), "alice@example.com");
    manager.load().unwrap();
    manager.record_quota(
        "bob@example.com",
        weekly("2026-10-28T09:00:00Z", in_days(1)),
    );
    assert_eq!(served(&mut manager, 1), ["alice@example.com"]);
}

#[test]
fn codex_poll_skips_reauth_and_disabled_credentials() {
    let tmp = tempdir().unwrap();
    let mut manager = refreshing_codex_manager(tmp.path());
    add_codex_sibling(tmp.path(), "alice@example.com");
    manager.load().unwrap();
    assert_eq!(manager.quota_candidates(900, 1_900_000_000).len(), 2);
    manager.record_refresh_exhausted("alice@example.com", "invalid");
    manager.disable("bob@example.com").unwrap();
    assert!(manager.quota_candidates(900, 1_900_000_000).is_empty());
    assert_eq!(record(&mut manager, "alice@example.com")["reauth"], true);
}
