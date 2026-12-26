use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::types::{ProviderId, ProviderKind, TokenData};
use crate::utils::{decode_jwt_payload, now_iso, sanitize_email};

#[derive(Debug, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: String,
    email: Option<String>,
    #[serde(rename = "type")]
    token_type: Option<String>,
    expired: String,
    account_uuid: Option<String>,
    id_token: Option<String>,
    last_refresh: Option<String>,
    plan_type: Option<String>,
    project_id: Option<String>,
}

/// Save an OAuth token under the provider-specific auth directory filename.
///
/// # Errors
///
/// Returns an error when the auth directory cannot be created, JSON cannot be encoded, or the token
/// file cannot be written/chmodded.
pub fn save_token(auth_dir: &Path, token: &TokenData) -> Result<PathBuf> {
    fs::create_dir_all(auth_dir)
        .with_context(|| format!("failed to create {}", auth_dir.display()))?;
    set_mode(auth_dir, 0o700)?;

    let provider_dir = auth_dir.join(token.provider.storage_dir());
    fs::create_dir_all(&provider_dir)
        .with_context(|| format!("failed to create {}", provider_dir.display()))?;
    set_mode(&provider_dir, 0o700)?;

    let filename = format!("{}.json", sanitize_email(&token.email));
    let path = provider_dir.join(filename);
    let stored = token_to_storage(token);
    fs::write(&path, serde_json::to_string_pretty(&stored)?)
        .with_context(|| format!("failed to write {}", path.display()))?;
    set_mode(&path, 0o600)?;
    // A fresh credential for a Disabled account enables it: logging in is the
    // operator asking to use the account, and a twin left behind would disable
    // it again at the next reload (disable-an-account AC-9).
    for (twin, held) in read_credentials(&provider_dir, Credential::Disabled, None)? {
        if held.email == token.email {
            fs::remove_file(&twin)
                .with_context(|| format!("failed to remove {}", twin.display()))?;
        }
    }
    Ok(path)
}

/// Which credential files a read selects: `<id>.json`, or a Disabled
/// account's `<id>.json.disabled` (disable-an-account).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Credential {
    Enabled,
    Disabled,
}

impl Credential {
    fn selects(self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        match self {
            // usage.json is per-provider state written by AccountManager, not
            // a credential; scanning it would log a spurious warning on every
            // startup.
            Self::Enabled => {
                path.extension().is_some_and(|ext| ext == "json") && name != "usage.json"
            }
            Self::Disabled => name.ends_with(".json.disabled"),
        }
    }
}

/// Every readable credential of one kind in one provider directory, with the
/// path it was read from, in path order. An unreadable file is skipped with a
/// warning, never fatal.
fn read_credentials(
    provider_dir: &Path,
    kind: Credential,
    provider: Option<&ProviderId>,
) -> Result<Vec<(PathBuf, TokenData)>> {
    if !provider_dir.exists() {
        return Ok(Vec::new());
    }
    let dir_id = provider_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut paths = fs::read_dir(provider_dir)
        .with_context(|| format!("failed to read {}", provider_dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read {}", provider_dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| kind.selects(path))
        .collect::<Vec<_>>();
    paths.sort();

    let mut tokens = Vec::new();
    for path in paths {
        let stored = match fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))
            .and_then(|text| {
                serde_json::from_str::<StoredToken>(&text)
                    .with_context(|| format!("failed to parse {}", path.display()))
            }) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(?error, path = %path.display(), "skipping unreadable token file");
                continue;
            }
        };
        let token = storage_to_token(stored, &dir_id);
        if provider.is_none_or(|p| {
            token.provider.kind == p.kind && token.provider.id.as_ref() == p.id.as_ref()
        }) {
            tokens.push((path, token));
        }
    }
    Ok(tokens)
}

/// Load the credentials of one provider's Disabled accounts.
///
/// # Errors
///
/// Returns an error when the provider directory exists but cannot be read.
pub fn load_disabled_tokens(auth_dir: &Path, provider: &ProviderId) -> Result<Vec<TokenData>> {
    Ok(read_credentials(
        &auth_dir.join(provider.storage_dir()),
        Credential::Disabled,
        Some(provider),
    )?
    .into_iter()
    .map(|(_, token)| token)
    .collect())
}

/// Rename an account's credential into the state asked for: `<file>.json` to
/// `<file>.json.disabled` to disable it, and back to enable it. The file is
/// found by the account it holds, not by its name, because a credential may
/// carry a name `save_token` would not give it. Returns whether a file was
/// renamed: `false` means no credential of the other state holds the account.
///
/// # Errors
///
/// Returns an error when the directory cannot be read or the rename fails.
pub fn set_credential_disabled(
    auth_dir: &Path,
    provider: &ProviderId,
    email: &str,
    disabled: bool,
) -> Result<bool> {
    let provider_dir = auth_dir.join(provider.storage_dir());
    let from = if disabled {
        Credential::Enabled
    } else {
        Credential::Disabled
    };
    let Some((path, _)) = read_credentials(&provider_dir, from, Some(provider))?
        .into_iter()
        .find(|(_, token)| token.email == email)
    else {
        return Ok(false);
    };
    let name = path.to_string_lossy();
    let target = if disabled {
        PathBuf::from(format!("{name}.disabled"))
    } else {
        PathBuf::from(name.trim_end_matches(".disabled"))
    };
    fs::rename(&path, &target).with_context(|| {
        format!(
            "failed to rename {} to {}",
            path.display(),
            target.display()
        )
    })?;
    Ok(true)
}

/// Load all readable provider token files from an auth directory.
///
/// Invalid token files are skipped, matching the Python implementation's permissive load behavior.
///
/// # Errors
///
/// Returns an error when the auth directory exists but cannot be read.
pub fn load_all_tokens(auth_dir: &Path, provider: Option<&ProviderId>) -> Result<Vec<TokenData>> {
    if !auth_dir.exists() {
        return Ok(Vec::new());
    }

    let scan_dirs: Vec<PathBuf> = if let Some(provider) = provider {
        vec![auth_dir.join(provider.storage_dir())]
    } else {
        // Scan only the known provider subdirectories; anything else in auth_dir (a
        // removed provider's directory, operator scratch) is not credentials.
        [ProviderKind::Anthropic, ProviderKind::Codex]
            .iter()
            .map(|kind| auth_dir.join(kind.canonical_id()))
            .collect()
    };

    let mut tokens = Vec::new();
    for provider_dir in scan_dirs {
        tokens.extend(
            read_credentials(&provider_dir, Credential::Enabled, provider)?
                .into_iter()
                .map(|(_, token)| token),
        );
    }
    Ok(tokens)
}

/// Move legacy flat-layout token files into per-id subdirectories. Returns the number of files
/// moved. Safe to call on every startup — no-op once layout is current.
///
/// Mapping: `claude-<rest>.json` → `anthropic/<rest>.json`,
/// `codex-<rest>.json` → `codex/<rest>.json`.
///
/// # Errors
///
/// Returns an error if a destination subdirectory cannot be created or a file cannot be moved.
pub fn migrate_legacy_layout(auth_dir: &Path) -> Result<usize> {
    if !auth_dir.exists() {
        return Ok(0);
    }
    let mappings = [("claude-", "anthropic"), ("codex-", "codex")];
    let mut moved = 0;
    for entry in
        fs::read_dir(auth_dir).with_context(|| format!("failed to read {}", auth_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        for (prefix, dest_dir) in mappings {
            if let Some(rest) = filename.strip_prefix(prefix) {
                let dest = auth_dir.join(dest_dir);
                fs::create_dir_all(&dest)
                    .with_context(|| format!("failed to create {}", dest.display()))?;
                set_mode(&dest, 0o700)?;
                let new_path = dest.join(rest);
                fs::rename(&path, &new_path).with_context(|| {
                    format!(
                        "failed to move {} -> {}",
                        path.display(),
                        new_path.display()
                    )
                })?;
                moved += 1;
                tracing::info!(from = %path.display(), to = %new_path.display(), "migrated legacy token file");
                break;
            }
        }
    }
    Ok(moved)
}

fn token_to_storage(token: &TokenData) -> StoredToken {
    StoredToken {
        access_token: token.access_token.clone(),
        refresh_token: token.refresh_token.clone(),
        email: Some(token.email.clone()),
        // The on-disk `token_type` discriminator is frozen at the v0.1 names ("claude" for
        // Anthropic, etc.) so files written by this version still load on older builds.
        // Filename prefixes (`anthropic-` etc.) are decoupled from this — see `save_token`.
        token_type: Some(match token.provider.kind {
            ProviderKind::Anthropic => "claude".to_string(),
            ProviderKind::Codex => "codex".to_string(),
            ProviderKind::Grok => "grok".to_string(),
            ProviderKind::Antigravity => "antigravity".to_string(),
            ProviderKind::Generic => "generic".to_string(),
        }),
        expired: token.expires_at.clone(),
        account_uuid: Some(token.account_uuid.clone()),
        id_token: token.id_token.clone(),
        last_refresh: Some(token.last_refresh_at.clone().unwrap_or_else(now_iso)),
        plan_type: token.plan_type.clone(),
        project_id: token.project_id.clone(),
    }
}

fn storage_to_token(stored: StoredToken, dir_id: &str) -> TokenData {
    let provider = match stored.token_type.as_deref() {
        Some("codex") => ProviderId::codex(),
        Some("grok") => ProviderId::grok(),
        Some("antigravity") => ProviderId::antigravity(),
        // The id lives in the directory name, not the file: a configured
        // provider's token_type is "generic" and its `providers:` entry name
        // is the subdirectory under auth-dir.
        Some("generic") => ProviderId::generic(dir_id),
        _ => ProviderId::anthropic(),
    };
    let plan_type = stored
        .plan_type
        .clone()
        .or_else(|| plan_type_from_id_token(stored.id_token.as_deref()));
    TokenData {
        access_token: stored.access_token,
        refresh_token: stored.refresh_token,
        email: stored.email.unwrap_or_else(|| "unknown".to_string()),
        expires_at: stored.expired,
        account_uuid: stored.account_uuid.unwrap_or_default(),
        provider,
        id_token: stored.id_token,
        last_refresh_at: stored.last_refresh,
        plan_type,
        project_id: stored.project_id,
    }
}

fn plan_type_from_id_token(id_token: Option<&str>) -> Option<String> {
    let claims = decode_jwt_payload(id_token?).ok()?;
    let auth = claims.get("https://api.openai.com/auth");
    auth.and_then(|auth| auth.get("chatgpt_plan_type"))
        .or_else(|| claims.get("chatgpt_plan_type"))
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?
        .permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("failed to chmod {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// The on-disk usage counters for one account. Only the running totals
/// persist; cooldown walls and failure streaks stay in-memory so a fresh
/// process always gets a clean retry.
#[derive(Debug, Default, Clone, Serialize)]
pub(crate) struct PersistedUsage {
    #[serde(rename = "total_requests")]
    pub(crate) requests: i64,
    #[serde(rename = "total_successes")]
    pub(crate) successes: i64,
    #[serde(rename = "total_failures")]
    pub(crate) failures: i64,
    #[serde(rename = "total_input_tokens")]
    pub(crate) input_tokens: i64,
    #[serde(rename = "total_output_tokens")]
    pub(crate) output_tokens: i64,
    #[serde(rename = "total_cache_creation_input_tokens")]
    pub(crate) cache_creation_input_tokens: i64,
    /// The 1h-retention share of the line above.
    #[serde(rename = "total_cache_creation_1h_input_tokens")]
    pub(crate) cache_creation_1h_input_tokens: i64,
    #[serde(rename = "total_cache_read_input_tokens")]
    pub(crate) cache_read_input_tokens: i64,
    #[serde(rename = "total_reasoning_output_tokens")]
    pub(crate) reasoning_output_tokens: i64,
    /// Per-model successes and their tokens, keyed by upstream model name.
    /// Absent in files written before usage-by-model: those load empty.
    pub(crate) models: BTreeMap<String, ModelUsage>,
    /// Per-local-day traffic, keyed `YYYY-MM-DD`. Absent in files written
    /// before usage-trend: those load empty and start bucketing now.
    pub(crate) days: BTreeMap<String, DayUsage>,
    /// When the account last served a request successfully, ISO-8601. Absent in
    /// files written before last-ok: those load `None` until the next success.
    pub(crate) last_success_at: Option<String>,
}

/// The relay's best local day, every account of every Pool summed
/// (status-is-health). Kept in its own file because the daily buckets it is
/// computed from are trimmed at [`RETENTION_DAYS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peak {
    pub(crate) date: String,
    pub(crate) tokens: i64,
}

static PEAK_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn peak_path(auth_dir: &Path) -> PathBuf {
    auth_dir.join("usage-peak.json")
}

/// The stored peak: `Ok(None)` only when there is no file. A file that
/// cannot be read or parsed is an error, never "no peak", because it may hold
/// a day the buckets no longer retain and replacing it would lower the peak.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or parsed.
pub(crate) fn load_peak(auth_dir: &Path) -> Result<Option<Peak>> {
    let path = peak_path(auth_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let field = |key: &str| value.get(key).cloned();
    match (
        field("date").as_ref().and_then(Value::as_str),
        field("tokens").as_ref().and_then(Value::as_i64),
    ) {
        (Some(date), Some(tokens)) => Ok(Some(Peak {
            date: date.to_string(),
            tokens,
        })),
        _ => anyhow::bail!("{} holds no date and tokens", path.display()),
    }
}

/// Write the peak, atomically and owner-only like every file beside it.
///
/// # Errors
///
/// Returns an error when the file cannot be written or moved into place.
pub(crate) fn save_peak(auth_dir: &Path, peak: &Peak) -> Result<()> {
    fs::create_dir_all(auth_dir)
        .with_context(|| format!("failed to create {}", auth_dir.display()))?;
    let path = peak_path(auth_dir);
    // One temp file per write: two writers never rename each other's file.
    let temp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        PEAK_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::write(
        &temp,
        serde_json::to_string_pretty(&json!({"date": peak.date, "tokens": peak.tokens}))?,
    )
    .with_context(|| format!("failed to write {}", temp.display()))?;
    fs::rename(&temp, &path)
        .with_context(|| format!("failed to move {} into place", temp.display()))?;
    set_mode(&path, 0o600)?;
    Ok(())
}

/// How many local days of buckets survive a write. Bounded on purpose: the
/// file is rewritten after every outcome, and days x accounts grows without
/// one (usage-trend AC-4).
pub(crate) const RETENTION_DAYS: i64 = 90;

/// Drop every bucket older than `cutoff` (a `YYYY-MM-DD` date). Pure over
/// its inputs so the window is testable for any day, not only today: the
/// format sorts lexicographically, which is also chronologically.
pub(crate) fn trim_days(
    days: &BTreeMap<String, DayUsage>,
    cutoff: &str,
) -> BTreeMap<String, DayUsage> {
    days.iter()
        .filter(|(date, _)| date.as_str() >= cutoff)
        .map(|(date, day)| (date.clone(), day.clone()))
        .collect()
}

/// What one model cost on one account. Successes only, by construction:
/// attempts and failures are recorded before a model is known to be served.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ModelUsage {
    pub(crate) successes: i64,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) cache_creation_input_tokens: i64,
    /// The 1h-retention share of the line above.
    pub(crate) cache_creation_1h_input_tokens: i64,
    pub(crate) cache_read_input_tokens: i64,
    pub(crate) reasoning_output_tokens: i64,
}

/// One local calendar day of an account's traffic. Carries the same eight
/// counters as the cumulative record so a later view — requests per day,
/// failures per day — needs no backfill; the trend renders tokens
/// (usage-trend AC-2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct DayUsage {
    pub(crate) requests: i64,
    pub(crate) successes: i64,
    pub(crate) failures: i64,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) cache_creation_input_tokens: i64,
    /// The 1h-retention share of the line above.
    pub(crate) cache_creation_1h_input_tokens: i64,
    pub(crate) cache_read_input_tokens: i64,
    pub(crate) reasoning_output_tokens: i64,
}

impl DayUsage {
    /// Fold one success's tokens into the day. The success itself is
    /// counted by the caller, which also counts the usage-less ones.
    pub(crate) fn add_tokens(&mut self, usage: &crate::types::UsageData) {
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_creation_input_tokens += usage.cache_creation_input_tokens;
        self.cache_creation_1h_input_tokens += usage.cache_creation_1h_input_tokens;
        self.cache_read_input_tokens += usage.cache_read_input_tokens;
        self.reasoning_output_tokens += usage.reasoning_output_tokens;
    }
}

impl ModelUsage {
    /// Fold one success's tokens into this model's counters. The success
    /// itself is counted by the caller, which also counts the usage-less
    /// ones (count-tokens, unparseable usage).
    pub(crate) fn add_tokens(&mut self, usage: &crate::types::UsageData) {
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_creation_input_tokens += usage.cache_creation_input_tokens;
        self.cache_creation_1h_input_tokens += usage.cache_creation_1h_input_tokens;
        self.cache_read_input_tokens += usage.cache_read_input_tokens;
        self.reasoning_output_tokens += usage.reasoning_output_tokens;
    }
}

/// Path of a provider's usage file: `~/.pengepul/<provider>/usage.json`.
/// Whether a provider's usage file is present but does not parse as a JSON object.
///
/// Used only to decide whether the load path may rewrite that file. `total_successes`
/// is a policy input now (`AccountState::failure_cooldown`, ADR-0020), so a file that
/// exists and cannot be read must not be replaced with zeros by a startup that never
/// served a request — the counters would regenerate, a cooldown ceiling earned by the
/// loss would not.
///
/// An absent file is not unreadable: there is no history to preserve, and the next
/// write creates one.
#[must_use]
pub(crate) fn usage_file_unreadable(auth_dir: &Path, provider: &ProviderId) -> bool {
    let path = usage_path(auth_dir, provider);
    let Ok(raw) = fs::read_to_string(&path) else {
        return false;
    };
    !serde_json::from_str::<Value>(&raw).is_ok_and(|value| value.is_object())
}

pub(crate) fn usage_path(auth_dir: &Path, provider: &ProviderId) -> PathBuf {
    auth_dir.join(provider.storage_dir()).join("usage.json")
}

/// Read a provider's usage counters (`<auth_dir>/<provider>/usage.json`). A missing or corrupted file yields an
/// empty map: usage is observability, never worth failing a startup over.
pub(crate) fn load_usage(
    auth_dir: &Path,
    provider: &ProviderId,
) -> BTreeMap<String, PersistedUsage> {
    let path = usage_path(auth_dir, provider);
    let path = path.as_path();
    let Ok(raw) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&raw) else {
        return BTreeMap::new();
    };
    entries
        .into_iter()
        .filter_map(|(email, entry)| {
            let usage = parse_persisted_usage(&entry)?;
            Some((email, usage))
        })
        .collect()
}

fn parse_persisted_usage(entry: &Value) -> Option<PersistedUsage> {
    let object = entry.as_object()?;
    // A counter that is not a JSON integer is still a counter. Reading `7122.0` or
    // `"7122"` as 0 would silently demote a proven account to a never-succeeded one, and
    // `total_successes` decides a cooldown ceiling now (ADR-0020), so this parse is as
    // forgiving as the zero-on-corruption contract it sits behind.
    let field = |key: &str| -> i64 {
        let Some(value) = object.get(key) else {
            return 0;
        };
        if let Some(int) = value.as_i64() {
            return int;
        }
        if let Some(float) = value.as_f64() {
            // `7122.0` is a valid counter, so render the truncated value and parse it
            // back. Deliberately not a cast: this keeps the conversion total (a NaN or a
            // value past i64 simply fails to parse and falls back to 0) and keeps the
            // crate's `-D warnings` gates clean without an allow.
            return format!("{:.0}", float.trunc()).parse::<i64>().unwrap_or(0);
        }
        value
            .as_str()
            .and_then(|text| text.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };
    Some(PersistedUsage {
        requests: field("total_requests"),
        successes: field("total_successes"),
        failures: field("total_failures"),
        input_tokens: field("total_input_tokens"),
        output_tokens: field("total_output_tokens"),
        cache_creation_input_tokens: field("total_cache_creation_input_tokens"),
        cache_creation_1h_input_tokens: field("total_cache_creation_1h_input_tokens"),
        cache_read_input_tokens: field("total_cache_read_input_tokens"),
        reasoning_output_tokens: field("total_reasoning_output_tokens"),
        models: parse_persisted_models(object.get("models")),
        days: parse_persisted_days(object.get("days")),
        last_success_at: object
            .get("last_success_at")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The `days` map of a usage entry. Missing (files written before
/// usage-trend) or malformed yields an empty map: the account totals still
/// load, and bucketing simply starts from here.
fn parse_persisted_days(entry: Option<&Value>) -> BTreeMap<String, DayUsage> {
    let Some(Value::Object(days)) = entry else {
        return BTreeMap::new();
    };
    days.iter()
        .filter_map(|(date, day)| {
            let object = day.as_object()?;
            let field = |key: &str| object.get(key).and_then(Value::as_i64).unwrap_or(0);
            Some((
                date.clone(),
                DayUsage {
                    requests: field("requests"),
                    successes: field("successes"),
                    failures: field("failures"),
                    input_tokens: field("input_tokens"),
                    output_tokens: field("output_tokens"),
                    cache_creation_input_tokens: field("cache_creation_input_tokens"),
                    cache_creation_1h_input_tokens: field("cache_creation_1h_input_tokens"),
                    cache_read_input_tokens: field("cache_read_input_tokens"),
                    reasoning_output_tokens: field("reasoning_output_tokens"),
                },
            ))
        })
        .collect()
}

/// The `models` map of a usage entry. Missing (files written before
/// usage-by-model) or malformed yields an empty map: the account totals
/// still load, and the breakdown simply starts from here.
fn parse_persisted_models(entry: Option<&Value>) -> BTreeMap<String, ModelUsage> {
    let Some(Value::Object(models)) = entry else {
        return BTreeMap::new();
    };
    models
        .iter()
        .filter_map(|(model, usage)| {
            let object = usage.as_object()?;
            let field = |key: &str| object.get(key).and_then(Value::as_i64).unwrap_or(0);
            Some((
                model.clone(),
                ModelUsage {
                    successes: field("successes"),
                    input_tokens: field("input_tokens"),
                    output_tokens: field("output_tokens"),
                    cache_creation_input_tokens: field("cache_creation_input_tokens"),
                    cache_creation_1h_input_tokens: field("cache_creation_1h_input_tokens"),
                    cache_read_input_tokens: field("cache_read_input_tokens"),
                    reasoning_output_tokens: field("reasoning_output_tokens"),
                },
            ))
        })
        .collect()
}

/// Atomically write a provider's usage counters: temp file + rename, so a crash mid-
/// write can never leave a truncated `usage.json`.
pub(crate) fn save_usage(
    auth_dir: &Path,
    provider: &ProviderId,
    usage: &BTreeMap<String, PersistedUsage>,
) -> Result<()> {
    let path = usage_path(auth_dir, provider);
    let path = path.as_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
        set_mode(dir, 0o700)?;
    }
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, serde_json::to_vec(usage)?)
        .with_context(|| format!("failed to write {}", temp.display()))?;
    fs::rename(&temp, path)
        .with_context(|| format!("failed to move {} into place", temp.display()))?;
    set_mode(path, 0o600)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        DayUsage, ModelUsage, PersistedUsage, ProviderId, ProviderKind, TokenData, load_all_tokens,
        load_usage, migrate_legacy_layout, save_token, save_usage,
    };
    use crate::types::UsageData;

    #[test]
    fn save_usage_writes_compact_json_with_the_existing_counter_keys() {
        use serde_json::{Value, json};
        use std::fs;

        let dir = tempfile::tempdir().expect("tempdir");
        let provider = ProviderId::generic("commandcode");
        let path = dir.path().join("commandcode/usage.json");
        fs::create_dir(path.parent().unwrap()).expect("provider directory");
        let original = json!({
            "a@example.com": {
                "total_requests": 13, "total_successes": 10, "total_failures": 3,
                "total_input_tokens": 101, "total_output_tokens": 112,
                "total_cache_creation_input_tokens": 113, "total_cache_creation_1h_input_tokens": 104,
                "total_cache_read_input_tokens": 105, "total_reasoning_output_tokens": 106,
                "last_success_at": "2026-09-06T12:00:00Z",
                "models": {"vendor/model": {
                    "successes": 7, "input_tokens": 71, "output_tokens": 82,
                    "cache_creation_input_tokens": 83, "cache_creation_1h_input_tokens": 74,
                    "cache_read_input_tokens": 75, "reasoning_output_tokens": 76
                }},
                "days": {"2026-09-06": {
                    "requests": 6, "successes": 5, "failures": 1,
                    "input_tokens": 51, "output_tokens": 62,
                    "cache_creation_input_tokens": 63, "cache_creation_1h_input_tokens": 54,
                    "cache_read_input_tokens": 55, "reasoning_output_tokens": 56
                }}
            },
            "legacy@example.com": {"total_requests": " 2 ", "total_successes": 2.0}
        });
        fs::write(&path, original.to_string()).expect("seed usage");
        let usage = load_usage(dir.path(), &provider);
        save_usage(dir.path(), &provider, &usage).expect("save usage");

        let bytes = fs::read(&path).expect("read usage");
        let saved: Value = serde_json::from_slice(&bytes).expect("parse usage");
        assert_eq!(saved["a@example.com"], original["a@example.com"]);
        let legacy = &saved["legacy@example.com"];
        assert_eq!(legacy["total_requests"], 2);
        assert_eq!(legacy["total_successes"], 2);
        assert_eq!(legacy["days"], json!({}));
        assert_eq!(legacy["models"], json!({}));
        assert_eq!(legacy.get("last_success_at"), Some(&Value::Null));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(bytes.len(), saved.to_string().len(), "write compact JSON");
    }

    #[test]
    fn usage_round_trips_the_long_cache_write_at_every_level() {
        // The 1h share is what makes a cache write's price readable: 2x base
        // input against 1.25x for 5m (ADR-0018). A restart that drops it
        // silently understates what long retention cost, so it has to survive
        // the file in the totals, the day bucket, and the per-model counters.
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = ProviderId::generic("commandcode");
        let usage = UsageData {
            input_tokens: 12,
            output_tokens: 5,
            cache_creation_input_tokens: 10416,
            cache_creation_1h_input_tokens: 7216,
            cache_read_input_tokens: 0,
            reasoning_output_tokens: 0,
        };

        let mut model = ModelUsage::default();
        model.add_tokens(&usage);
        model.add_tokens(&usage);
        let mut day = DayUsage::default();
        day.add_tokens(&usage);
        let record = PersistedUsage {
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            cache_creation_1h_input_tokens: usage.cache_creation_1h_input_tokens,
            models: BTreeMap::from([("claude-sonnet-5".to_string(), model)]),
            days: BTreeMap::from([("2026-09-06".to_string(), day)]),
            ..PersistedUsage::default()
        };
        save_usage(
            dir.path(),
            &provider,
            &BTreeMap::from([("k@example.com".to_string(), record)]),
        )
        .expect("save usage");

        let loaded = load_usage(dir.path(), &provider);
        let back = loaded.get("k@example.com").expect("the account");
        assert_eq!(back.cache_creation_1h_input_tokens, 7216);
        assert_eq!(back.days["2026-09-06"].cache_creation_1h_input_tokens, 7216);
        assert_eq!(
            back.models["claude-sonnet-5"].cache_creation_1h_input_tokens, 14432,
            "add_tokens replaced the long-write counter instead of folding into it"
        );
        // The 5m share is the remainder, never a second stored number that
        // could disagree with the total.
        assert_eq!(
            back.cache_creation_input_tokens - back.cache_creation_1h_input_tokens,
            3200
        );
    }

    fn token(provider: ProviderId, email: &str) -> TokenData {
        TokenData {
            access_token: "a".into(),
            refresh_token: "r".into(),
            email: email.into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            account_uuid: "u".into(),
            provider,
            id_token: None,
            last_refresh_at: None,
            plan_type: None,
            project_id: None,
        }
    }

    #[test]
    fn save_token_writes_under_per_id_subdirectory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path =
            save_token(dir.path(), &token(ProviderId::anthropic(), "alice@x.com")).expect("save");
        let relative = path.strip_prefix(dir.path()).expect("under dir");
        let components: Vec<_> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        assert_eq!(components.len(), 2, "{components:?}");
        assert_eq!(components[0], "anthropic");
        assert!(
            std::path::Path::new(&components[1])
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        );
    }

    #[test]
    fn project_id_round_trips_through_storage_and_older_files_still_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut antigravity = token(ProviderId::antigravity(), "operator@example.com");
        antigravity.project_id = Some("cloud-code-project".to_string());
        save_token(dir.path(), &antigravity).expect("save");
        let loaded = load_all_tokens(dir.path(), Some(&ProviderId::antigravity())).expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].project_id.as_deref(), Some("cloud-code-project"));

        // A credential written before the field existed carries no key at all;
        // it must load rather than be skipped as unreadable.
        let older = dir
            .path()
            .join("antigravity")
            .join("older@example.com.json");
        std::fs::write(
            &older,
            r#"{"access_token":"a","refresh_token":"r","email":"older@example.com",
                "expired":"2099-01-01T00:00:00Z","type":"antigravity"}"#,
        )
        .expect("write");
        let loaded = load_all_tokens(dir.path(), Some(&ProviderId::antigravity())).expect("load");
        assert_eq!(loaded.len(), 2, "an older file must still load");
        assert!(
            loaded
                .iter()
                .any(|t| t.email == "older@example.com" && t.project_id.is_none())
        );
    }

    #[test]
    fn load_all_tokens_reads_per_id_subdirectories() {
        let dir = tempfile::tempdir().expect("tempdir");
        save_token(dir.path(), &token(ProviderId::anthropic(), "alice@x.com"))
            .expect("save anthropic");
        save_token(dir.path(), &token(ProviderId::codex(), "bob@y.com")).expect("save codex");
        // A configured provider's directory IS read when asked for by id.
        save_token(
            dir.path(),
            &token(ProviderId::generic("groq"), "key-a1b2c3d4"),
        )
        .expect("save groq");
        // A removed provider's directory must never be read as credentials, even
        // through the unfiltered load path. Seed a valid-shaped token with a
        // distinctive email so a regression would show up in the result set.
        let unknown_dir = dir.path().join("opencode");
        std::fs::create_dir_all(&unknown_dir).expect("unknown dir");
        std::fs::write(
            unknown_dir.join("x.json"),
            r#"{"access_token":"a","refresh_token":"r","email":"stray@x.com","expired":"2099-01-01T00:00:00Z"}"#,
        )
        .expect("unknown token");

        let all = load_all_tokens(dir.path(), None).expect("load");
        assert_eq!(all.len(), 2);
        let kinds: Vec<_> = all.iter().map(|t| t.provider.kind).collect();
        assert!(kinds.contains(&ProviderKind::Anthropic));
        assert!(kinds.contains(&ProviderKind::Codex));
        assert!(
            all.iter().all(|t| t.email != "stray@x.com"),
            "unknown subdirectory must not be read as credentials"
        );

        let just_anthropic =
            load_all_tokens(dir.path(), Some(&ProviderId::anthropic())).expect("load anthropic");
        assert_eq!(just_anthropic.len(), 1);
        assert_eq!(just_anthropic[0].provider.kind, ProviderKind::Anthropic);

        let just_groq =
            load_all_tokens(dir.path(), Some(&ProviderId::generic("groq"))).expect("load groq");
        assert_eq!(just_groq.len(), 1);
        assert_eq!(just_groq[0].provider.kind, ProviderKind::Generic);
        assert_eq!(just_groq[0].provider.id.as_ref(), "groq");
        assert_eq!(just_groq[0].access_token, "a");
    }

    #[test]
    fn migrate_legacy_layout_moves_files_into_subdirs_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth = dir.path();
        std::fs::create_dir_all(auth).unwrap();
        std::fs::write(
            auth.join("claude-alice_at_x.com.json"),
            r#"{"access_token":"a","refresh_token":"r","expired":"2099-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(auth.join("codex-bob_at_y.com.json"), r#"{"access_token":"a","refresh_token":"r","expired":"2099-01-01T00:00:00Z","type":"codex"}"#).unwrap();
        std::fs::write(auth.join("unrelated.txt"), "ignore me").unwrap();

        let moved = migrate_legacy_layout(auth).expect("migrate");
        assert_eq!(moved, 2);

        assert!(auth.join("anthropic/alice_at_x.com.json").exists());
        assert!(auth.join("codex/bob_at_y.com.json").exists());
        assert!(!auth.join("claude-alice_at_x.com.json").exists());
        assert!(auth.join("unrelated.txt").exists());

        // Idempotent: second call moves nothing.
        let again = migrate_legacy_layout(auth).expect("migrate again");
        assert_eq!(again, 0);
    }
}

#[cfg(test)]
mod retention_tests {
    use super::{DayUsage, trim_days};
    use std::collections::BTreeMap;

    fn days(dates: &[&str]) -> BTreeMap<String, DayUsage> {
        dates
            .iter()
            .map(|date| {
                (
                    (*date).to_string(),
                    DayUsage {
                        requests: 1,
                        ..DayUsage::default()
                    },
                )
            })
            .collect()
    }

    /// The window is inclusive of its cutoff: the boundary day survives,
    /// the day before it does not. Pure over the cutoff, so this is
    /// testable for any day rather than only today.
    #[test]
    fn trim_keeps_the_cutoff_day_and_drops_the_one_before() {
        let kept = trim_days(
            &days(&["2026-06-07", "2026-06-08", "2026-06-09"]),
            "2026-06-08",
        );
        assert_eq!(
            kept.keys().collect::<Vec<_>>(),
            vec!["2026-06-08", "2026-06-09"]
        );
    }

    #[test]
    fn trim_crosses_a_year_boundary_by_date_not_by_number() {
        // Lexicographic order on %Y-%m-%d is chronological, which is what
        // makes the string compare correct across a year end.
        let kept = trim_days(
            &days(&["2025-12-30", "2025-12-31", "2026-01-01"]),
            "2025-12-31",
        );
        assert_eq!(
            kept.keys().collect::<Vec<_>>(),
            vec!["2025-12-31", "2026-01-01"]
        );
    }

    #[test]
    fn trim_of_an_empty_map_is_empty_not_a_panic() {
        assert!(trim_days(&BTreeMap::new(), "2026-06-08").is_empty());
    }
}
