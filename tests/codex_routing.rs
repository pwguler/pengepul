use pengepul::config::reread_config;
#[test]
fn accepts_the_optional_codex_profile_and_rejects_bad_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.yaml");
    let accepts = |settings: &str| {
        std::fs::write(
            &path,
            format!("api-keys: [test]\ncodex-routing:\n  {settings}\n"),
        )
        .unwrap();
        reread_config(&path).is_ok()
    };
    assert!(accepts(
        "strategy: weighted-round-robin\n  session-affinity: true\n  session-affinity-ttl: 1h\n  accounts: {a: {weight: 3}}"
    ));
    for invalid in [
        "strategy: random",
        "accounts: {a: {prefix: anthropic}}",
        "accounts: {a: {prefix: groq}}\nproviders: {groq: {base-url: https://api.groq.com/openai/v1}}",
        "session-affinity-ttl: 0s",
        "session-affinity-ttl: nonsense",
        "cooldown: {status-code: 200}",
        "accounts: {a: {weight: 1000001}}",
        "session-affinity-rebind-on: always",
        "unknown: true",
    ] {
        assert!(!accepts(invalid), "{invalid}");
    }
}
