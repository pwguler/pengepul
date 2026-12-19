use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    #[default]
    RoundRobin,
    WeightedRoundRobin,
    FillFirst,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Rebind {
    #[default]
    Any,
    Quota,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct CodexRouting {
    pub strategy: Strategy,
    pub session_affinity: bool,
    pub session_affinity_ttl: String,
    pub session_affinity_subagents: bool,
    pub session_affinity_rebind_on: Rebind,
    pub session_affinity_rebind_on_models: Vec<String>,
    pub force_model_prefix: bool,
    pub retry: Retry,
    pub cooldown: Cooldown,
    pub accounts: BTreeMap<String, Credential>,
}
impl Default for CodexRouting {
    fn default() -> Self {
        Self {
            strategy: Strategy::RoundRobin,
            session_affinity: false,
            session_affinity_ttl: "1h".into(),
            session_affinity_subagents: true,
            session_affinity_rebind_on: Rebind::Any,
            session_affinity_rebind_on_models: vec![],
            force_model_prefix: false,
            retry: Retry::default(),
            cooldown: Cooldown::default(),
            accounts: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Retry {
    pub request_retry: u32,
    pub max_retry_credentials: usize,
    pub max_retry_interval: i32,
}
impl Default for Retry {
    fn default() -> Self {
        Self {
            request_retry: 3,
            max_retry_credentials: 0,
            max_retry_interval: 30,
        }
    }
}
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Cooldown {
    pub disable_cooling: bool,
    pub save_cooldown_status: bool,
    pub transient_error_cooldown_seconds: i32,
    pub status_code: u16,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Credential {
    pub priority: i64,
    pub weight: i32,
    pub prefix: String,
    pub request_retry: i32,
    pub disable_cooling: Option<bool>,
}
impl Default for Credential {
    fn default() -> Self {
        Self {
            priority: 0,
            weight: 1,
            prefix: String::new(),
            request_retry: -1,
            disable_cooling: None,
        }
    }
}

impl CodexRouting {
    pub(super) fn ttl(&self) -> Option<Duration> {
        let mut rest = self.session_affinity_ttl.as_str();
        let mut seconds = 0.;
        while !rest.is_empty() {
            let n = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
            let value = rest[..n].parse::<f64>().ok()?;
            let (suffix, unit) = [
                ("ms", 0.001),
                ("us", 1e-6),
                ("µs", 1e-6),
                ("ns", 1e-9),
                ("s", 1.),
                ("m", 60.),
                ("h", 3600.),
            ]
            .into_iter()
            .find(|(s, _)| rest[n..].starts_with(s))?;
            rest = &rest[n + suffix.len()..];
            seconds += value * unit;
        }
        Duration::try_from_secs_f64(seconds)
            .ok()
            .filter(|d| !d.is_zero())
    }
    pub(crate) fn validate(&self, providers: &std::collections::HashSet<&str>) -> Result<()> {
        ensure!(
            self.ttl().is_some(),
            "invalid codex-routing session-affinity-ttl"
        );
        ensure!(
            matches!(self.cooldown.status_code, 0 | 400..=599),
            "invalid cooldown status-code"
        );
        ensure!(
            self.cooldown.transient_error_cooldown_seconds >= -1,
            "invalid transient cooldown"
        );
        for a in self.accounts.values() {
            ensure!(a.weight <= 1_000_000, "invalid Codex weight");
            ensure!(
                !providers.contains(a.prefix.as_str())
                    && !a.prefix.contains('/')
                    && a.prefix.trim() == a.prefix,
                "invalid or reserved Codex prefix"
            );
        }
        Ok(())
    }
    pub(crate) fn prefixed<'a>(&self, id: &'a str) -> Option<(&'a str, &'a str)> {
        let (prefix, model) = id.split_once('/')?;
        (!prefix.is_empty() && self.accounts.values().any(|a| a.prefix == prefix))
            .then_some((prefix, model))
    }
}
