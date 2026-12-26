mod config;
pub use config::*;
#[cfg(test)]
mod tests;
use super::{AccountManager, AccountResult, AffinityOutcome, unix_now};
use axum::http::HeaderMap;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};

type Id = [u8; 32];
fn hash(s: &str) -> Id {
    Sha256::digest(s).into()
}
fn base(model: &str) -> &str {
    model.split('(').next().unwrap_or(model)
}

pub(crate) struct Route {
    model: String,
    prefix: Option<String>,
    id: Option<Id>,
    parent: Option<Id>,
    guardian: bool,
    turns: Vec<Id>,
}
impl Route {
    pub(crate) fn new(
        model: &str,
        prefix: Option<&str>,
        headers: &HeaderMap,
        body: &Value,
    ) -> Self {
        let header = |name: &str| headers.get(name)?.to_str().ok().filter(|v| !v.is_empty());
        let field = |path: &str| body.pointer(path)?.as_str().filter(|v| !v.is_empty());
        let meta = header("x-codex-turn-metadata")
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_default();
        let meta_field = |key: &str| meta[key].as_str().filter(|s| !s.is_empty());
        let session = header("session-id")
            .or_else(|| header("session_id"))
            .or_else(|| meta_field("session_id"));
        let thread = header("thread-id")
            .or_else(|| header("thread_id"))
            .or_else(|| meta_field("thread_id"))
            .or_else(|| field("/thread_id"))
            .or_else(|| field("/metadata/thread_id"));
        let parent = header("x-codex-parent-thread-id")
            .or_else(|| meta_field("parent_thread_id"))
            .or_else(|| meta_field("forked_from_thread_id"))
            .or_else(|| field("/forked_from_thread_id"))
            .or_else(|| header("x-parent-session-id"))
            .or_else(|| field("/parent_session_id"))
            .or_else(|| field("/metadata/parent_session_id"))
            .or_else(|| session.filter(|_| thread.is_some() && session != thread));
        let agent = meta_field("agent_name")
            .map(|name| name.trim_start_matches("/root/").trim_start_matches('/'))
            .filter(|s| !matches!(*s, "" | "main" | "root"));
        let agent_id = session
            .zip(agent)
            .map(|(sid, name)| format!("{sid}:agent:{name}"));
        let id = header("x-claude-code-session-id")
            .or(agent_id.as_deref())
            .or(thread)
            .or(session)
            .or_else(|| {
                [
                    "x-http-session-id",
                    "x-session-id",
                    "x-session-affinity",
                    "x-slot-session-id",
                    "x-conversation-id",
                    "x-thread-id",
                ]
                .into_iter()
                .find_map(header)
            })
            .or_else(|| {
                [
                    "/conversation/id",
                    "/conversation",
                    "/conversation_id",
                    "/prompt_cache_key",
                    "/session_id",
                    "/sessionId",
                    "/metadata/session_id",
                    "/chat_id",
                    "/metadata/execution_session_id",
                    "/metadata/user_id",
                ]
                .into_iter()
                .find_map(field)
            });
        let input = body.get("input").unwrap_or(&body["messages"]);
        let turns = if id.is_some() {
            vec![]
        } else if let Some(items) = input.as_array() {
            items
                .iter()
                .filter(|v| !matches!(v["role"].as_str(), Some("system" | "developer")))
                .map(|v| hash(&v.to_string()))
                .collect()
        } else {
            input.as_str().map(hash).into_iter().collect()
        };
        Self {
            model: model.into(),
            prefix: prefix.map(str::to_owned),
            id: id.map(hash),
            parent: parent
                .or_else(|| session.filter(|_| agent_id.is_some()))
                .map(hash),
            guardian: header("x-openai-subagent")
                .is_some_and(|v| v.eq_ignore_ascii_case("guardian")),
            turns,
        }
    }
    fn allows(&self, cfg: &CodexRouting, a: &Credential) -> bool {
        self.prefix.as_ref().map_or(
            !cfg.force_model_prefix || a.prefix.is_empty() || a.prefix == self.model,
            |p| p == &a.prefix,
        ) && (cfg.strategy != Strategy::WeightedRoundRobin || a.weight > 0)
    }
}
struct Binding {
    email: String,
    last: f64,
    turns: Vec<Id>,
    sequence: u64,
}
type Key = (String, Option<String>, Id);
#[derive(serde::Deserialize, serde::Serialize, Default)]
struct Cooling {
    until: f64,
    kind: String,
    level: u32,
}
// Use digests for both account and model identifiers on disk.
fn scope(email: &str, model: &str) -> String {
    super::sha256_hex(&format!("{email}\0{model}"))
}

type Pool = (String, Vec<String>);
pub(super) struct Router {
    config: CodexRouting,
    ttl: f64,
    cooling: BTreeMap<String, Cooling>,
    bindings: BTreeMap<Key, Binding>,
    sequence: u64,
    credits: BTreeMap<Pool, Vec<i64>>,
    cursor: BTreeMap<Pool, usize>,
}
#[derive(Default)]
pub(crate) struct Plan {
    round: u32,
    tried: Vec<String>,
    pub(crate) status: u16,
    pub(crate) pin: Option<String>,
}
impl Plan {
    pub(crate) fn retry(&mut self, status: u16) -> bool {
        self.status = status;
        matches!(status, 401..=403 | 408 | 429 | 500 | 502..=599)
    }
}
struct Candidate<'a> {
    email: &'a str,
    until: f64,
    failure: Option<String>,
}
impl Router {
    fn new(config: CodexRouting) -> Self {
        Self {
            cooling: BTreeMap::new(),
            ttl: config
                .ttl()
                .unwrap_or(Duration::from_hours(1))
                .as_secs_f64(),
            config,
            bindings: BTreeMap::new(),
            credits: BTreeMap::new(),
            cursor: BTreeMap::new(),
            sequence: 0,
        }
    }
    fn policy(&self, q: &Route) -> Rebind {
        if self
            .config
            .session_affinity_rebind_on_models
            .iter()
            .any(|m| base(m).eq_ignore_ascii_case(base(&q.model)))
        {
            Rebind::Never
        } else {
            self.config.session_affinity_rebind_on
        }
    }
    fn identity(&self, q: &Route) -> Option<Key> {
        if !self.config.session_affinity {
            return None;
        }
        let key = |id| (q.model.clone(), q.prefix.clone(), id);
        if let Some(id) = q.id {
            return Some(key(id));
        }
        let first = q.turns.first()?;
        let tail = &q.turns[q.turns.len().saturating_sub(128)..];
        // Anonymous histories may have a summary followed by a suffix of an older conversation.
        self.bindings
            .iter()
            .filter(|((m, p, _), b)| m == &q.model && p == &q.prefix && !b.turns.is_empty())
            .filter_map(|(k, b)| {
                let prefix = b
                    .turns
                    .iter()
                    .zip(&q.turns)
                    .take_while(|(a, b)| a == b)
                    .count();
                // Only a matching pair can end a shared suffix. Walk backward
                // from those pairs instead of scanning every possible length.
                let shared = b.turns.last_chunk::<2>().map_or(0, |pair| {
                    tail.windows(2)
                        .enumerate()
                        .filter(|(_, w)| *w == pair)
                        .map(|(i, _)| {
                            b.turns
                                .iter()
                                .rev()
                                .zip(tail[..i + 2].iter().rev())
                                .take_while(|(x, y)| x == y)
                                .count()
                        })
                        .max()
                        .unwrap_or_default()
                });
                let score = prefix.max(shared);
                (score > 0).then_some((score, b.sequence, k))
            })
            .max()
            .map(|(_, _, k)| k.clone())
            .or_else(|| Some(key(*first)))
    }
    fn inherited(&self, q: &Route) -> Option<&str> {
        let parent = q.parent?;
        if !self.config.session_affinity_subagents || !self.config.session_affinity {
            return None;
        }
        self.bindings
            .iter()
            .filter(|((m, p, id), _)| {
                *id == parent && p == &q.prefix && (q.guardian || *m == q.model)
            })
            .max_by_key(|(_, b)| b.sequence)
            .map(|(_, b)| b.email.as_str())
    }
    fn credential(&self, email: &str) -> Credential {
        self.config.accounts.get(email).cloned().unwrap_or_default()
    }
    fn choose(
        &mut self,
        q: &Route,
        plan: &mut Plan,
        pool: &[Candidate<'_>],
        now: f64,
    ) -> Option<(String, bool)> {
        self.bindings.retain(|_, b| now - b.last < self.ttl);
        let key = self.identity(q);
        let bound = key
            .as_ref()
            .and_then(|k| self.bindings.get(k))
            .map(|b| b.email.as_str());
        let preferred = plan.pin.as_deref().or(bound).or_else(|| self.inherited(q));
        let required = plan
            .pin
            .as_deref()
            .or_else(|| bound.filter(|_| self.policy(q) == Rebind::Never));
        let mut ready = vec![];
        for c in pool {
            let a = self.credential(c.email);
            let rounds = u32::try_from(a.request_retry).unwrap_or(self.config.retry.request_retry);
            if c.until <= now
                && rounds >= plan.round
                && q.allows(&self.config, &a)
                && !plan.tried.iter().any(|e| e == c.email)
            {
                ready.push((c.email.to_owned(), a));
            }
        }
        ready.sort_by(|a, b| a.0.cmp(&b.0));
        let sticky = ready.iter().find(|(e, _)| Some(e.as_str()) == preferred);
        if required.is_some() && sticky.is_none() {
            return None;
        }
        let tier = sticky
            .map(|(_, a)| a.priority)
            .or_else(|| ready.iter().map(|(_, a)| a.priority).max())?;
        let pinned = sticky.map(|(e, _)| e.clone());
        let preserve = sticky.is_none()
            && self.policy(q) == Rebind::Quota
            && bound.is_some_and(|email| {
                pool.iter().any(|c| {
                    c.email == email && matches!(c.failure.as_deref(), Some("server" | "network"))
                })
            });
        ready.retain(|(_, a)| a.priority == tier);
        let email = self.rotate(&q.model, &ready, pinned.as_deref());
        if let Some(key) = key
            && !preserve
        {
            self.sequence += 1;
            if self.bindings.len() >= 4096
                && !self.bindings.contains_key(&key)
                && let Some(old) = self
                    .bindings
                    .iter()
                    .min_by_key(|(_, b)| b.sequence)
                    .map(|(k, _)| k.clone())
            {
                self.bindings.remove(&old);
            }
            let start = q.turns.len().saturating_sub(128);
            self.bindings.insert(
                key,
                Binding {
                    email: email.clone(),
                    last: now,
                    turns: q.turns[start..].to_vec(),
                    sequence: self.sequence,
                },
            );
        }
        plan.tried.push(email.clone());
        Some((email, pinned.is_some()))
    }
    fn rotate(&mut self, model: &str, pool: &[(String, Credential)], pin: Option<&str>) -> String {
        let key = (
            model.to_owned(),
            pool.iter().map(|(e, _)| e.clone()).collect(),
        );
        let index = match self.config.strategy {
            Strategy::FillFirst => 0,
            Strategy::RoundRobin => {
                if self.cursor.len() >= 4096 && !self.cursor.contains_key(&key) {
                    self.cursor.pop_first();
                }
                let next = self.cursor.entry(key).or_default();
                let idx = *next;
                if pin.is_none() {
                    *next = (idx + 1) % pool.len();
                }
                idx
            }
            Strategy::WeightedRoundRobin => {
                if self.credits.len() >= 4096 && !self.credits.contains_key(&key) {
                    self.credits.pop_first();
                }
                let credit = self
                    .credits
                    .entry(key)
                    .or_insert_with(|| vec![0; pool.len()]);
                let mut updated = credit.clone();
                let mut total = 0;
                for (value, (_, a)) in updated.iter_mut().zip(pool) {
                    let w = i64::from(a.weight);
                    *value += w;
                    total += w;
                }
                let idx = pool
                    .iter()
                    .position(|(e, _)| Some(e.as_str()) == pin)
                    .unwrap_or_else(|| {
                        (0..pool.len())
                            .min_by_key(|&i| -updated[i])
                            .unwrap_or_default()
                    });
                updated[idx] -= total;
                let cap = 32 * total;
                if pin.is_none() || updated.iter().all(|v| v.abs() <= cap) {
                    for v in &mut updated {
                        *v = (*v).clamp(-cap, cap);
                    }
                    *credit = updated;
                }
                idx
            }
        };
        pin.unwrap_or(&pool[index].0).to_owned()
    }
}

impl Router {
    pub(super) fn cooldown(&self, email: &str, kind: &str) -> Option<f64> {
        if self
            .credential(email)
            .disable_cooling
            .unwrap_or(self.config.cooldown.disable_cooling)
        {
            return Some(0.);
        }
        match kind {
            "network" | "server" => Some(
                match self.config.cooldown.transient_error_cooldown_seconds {
                    -1 => 0.,
                    0 => 60.,
                    s => f64::from(s),
                },
            ),
            "auth" | "forbidden" | "billing" => Some(1800.),
            _ => None,
        }
    }
    fn next(
        &mut self,
        q: &Route,
        plan: &mut Plan,
        pool: &[Candidate<'_>],
        now: f64,
    ) -> Result<Option<(String, bool)>, Duration> {
        let cap = self.config.retry.max_retry_credentials;
        loop {
            if (cap == 0 || plan.tried.len() < cap)
                && let Some(pick) = self.choose(q, plan, pool, now)
            {
                return Ok(Some(pick));
            }
            if plan.tried.is_empty() || !matches!(plan.status, 403 | 408 | 429 | 500 | 502..=504) {
                return Ok(None);
            }
            let Some(round) = plan.round.checked_add(1) else {
                return Ok(None);
            };
            let pinned = if self.policy(q) == Rebind::Never {
                self.identity(q)
                    .and_then(|k| self.bindings.get(&k))
                    .map(|b| b.email.as_str())
            } else {
                None
            };
            let Some(until) = pool
                .iter()
                .filter(|c| {
                    let a = self.credential(c.email);
                    pinned.is_none_or(|p| p == c.email)
                        && q.allows(&self.config, &a)
                        && u32::try_from(a.request_retry).unwrap_or(self.config.retry.request_retry)
                            >= round
                })
                .map(|c| c.until)
                .min_by(f64::total_cmp)
            else {
                return Ok(None);
            };
            plan.round = round;
            plan.tried.clear();
            if until > now {
                if until - now > f64::from(self.config.retry.max_retry_interval) {
                    return Ok(None);
                }
                return Err(Duration::from_secs_f64(until - now));
            }
        }
    }
}
pub(super) fn save_cooldowns(auth_dir: &std::path::Path, data: &[u8]) {
    let dir = auth_dir.join("codex");
    let temp = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    if let Err(error) =
        std::fs::write(&temp, data).and_then(|()| std::fs::rename(&temp, dir.join("routing.cds")))
    {
        tracing::warn!(%error, "saving Codex cooldowns failed");
    }
}

impl AccountManager {
    pub(crate) fn configure_codex(&mut self, config: CodexRouting) {
        let mut router = Router::new(config);
        if router.config.cooldown.save_cooldown_status
            && let Ok(bytes) = std::fs::read(self.auth_dir.join("codex/routing.cds"))
            && let Ok(mut saved) = serde_json::from_slice::<BTreeMap<String, Cooling>>(&bytes)
        {
            let now = unix_now();
            // Older profiles persisted upstream 404s as model cooldowns.
            saved.retain(|_, c| c.until > now && c.kind != "unsupported");
            for (email, state) in &mut self.accounts {
                if let Some(c) = saved.remove(&scope(email, "")) {
                    state.cooldown_until = c.until;
                    state.last_failure_kind = Some(c.kind);
                }
            }
            router.cooling = saved;
        }
        self.codex_router = Some(router);
    }

    pub(crate) fn codex_model_failure(
        &mut self,
        email: &str,
        model: &str,
        kind: &str,
        hint: Option<Duration>,
    ) {
        let router = self.codex_router.as_mut().expect("Codex profile");
        let key = scope(email, model);
        let now = unix_now();
        let level = router
            .cooling
            .get(&key)
            .filter(|c| c.kind == "rate_limit")
            .map_or(0, |c| c.level.min(11));
        let seconds = router
            .cooldown(email, kind)
            .unwrap_or_else(|| f64::from(1_u32 << level).min(1800.));
        let seconds = if seconds > 0. {
            hint.map_or(seconds, |d| {
                d.as_secs_f64().min(super::RETRY_HINT_CEILING_SECONDS)
            })
        } else {
            0.
        };
        if router.cooling.len() >= 4096 {
            router.cooling.retain(|_, c| c.until > now);
        }
        let c = router.cooling.entry(key).or_default();
        if c.until <= now + seconds {
            *c = Cooling {
                until: now + seconds,
                kind: kind.to_owned(),
                level: level + 1,
            };
        }
        // Keep request accounting independent from the account-wide cooldown.
        if let Some(state) = self.accounts.get_mut(email) {
            state.last_failure_at = Some(super::now_iso());
            state.last_error = Some(format!("{model}: {kind}"));
        }
        self.apply_refusal(email);
    }

    pub(super) fn clear_model_failure(&mut self, email: &str, model: &str) {
        if let Some(r) = self.codex_router.as_mut() {
            r.cooling.remove(&scope(email, model));
        }
    }
    pub(super) fn cooldown_snapshot(&self) -> Option<Vec<u8>> {
        let router = self
            .codex_router
            .as_ref()
            .filter(|r| r.config.cooldown.save_cooldown_status)?;
        let now = unix_now();
        let global: BTreeMap<_, _> = self
            .accounts
            .iter()
            .filter(|(_, s)| s.cooldown_until > now)
            .map(|(email, s)| {
                (
                    scope(email, ""),
                    Cooling {
                        until: s.cooldown_until,
                        kind: s.last_failure_kind.clone().unwrap_or_default(),
                        level: 0,
                    },
                )
            })
            .collect();
        let data: BTreeMap<_, _> = router
            .cooling
            .iter()
            .chain(global.iter())
            .filter(|(_, s)| s.until > now)
            .collect();
        Some(serde_json::to_vec(&data).expect("serializable cooldowns"))
    }

    pub(crate) fn routed(&mut self, q: &Route, plan: &mut Plan) -> Result<AccountResult, Duration> {
        let now = unix_now();
        let router = self.codex_router.as_mut().expect("Codex routing enabled");
        let pool: Vec<_> = self
            .order
            .iter()
            .filter_map(|email| {
                let state = self.accounts.get(email)?;
                let cooling = router.cooling.get(&scope(email, &q.model));
                (!state.disabled).then_some(Candidate {
                    email,
                    until: state.cooldown_until.max(cooling.map_or(0., |c| c.until)),
                    failure: cooling
                        .map(|c| c.kind.clone())
                        .or_else(|| state.last_failure_kind.clone()),
                })
            })
            .collect();
        let picked = router.next(q, plan, &pool, now)?;
        let retry_after_seconds = pool
            .iter()
            .filter(|c| q.allows(&router.config, &router.credential(c.email)))
            .map(|c| c.until - now)
            .min_by(f64::total_cmp)
            .filter(|t| *t > 0.);
        Ok(AccountResult {
            account: picked.as_ref().and_then(|(email, _)| self.account(email)),
            failure_kind: None,
            retry_after_seconds,
            affinity: if picked.is_some_and(|(_, sticky)| sticky) {
                AffinityOutcome::Honored
            } else {
                AffinityOutcome::Rotation
            },
        })
    }
}
