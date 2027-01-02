// ===========================================================================
// quota/arbiter/enforce — acting on a decision.
//
// Two things follow the pick:
//
//   running sessions   switched with `POST /api/session/{id}/model`, told
//                      why through a steered notice
//   new sessions       the agents' default model in OpenCode's config,
//                      `PATCH /api/experimental/config`
//
// What it will not do:
//
//   - touch a subagent, or a session that is not running;
//   - second-guess a change made by hand less than `manual_cooldown_secs`
//     ago, or one the quota guard made;
//   - move a session off a provider whose reading is stale or failed —
//     nothing says it got worse;
//   - move a session before `min_stay_secs` are up on its model, unless
//     the provider is spent: that moves at once;
//   - move a session on a flagship model for any reason but its provider
//     being spent, or having no credential.
//
// Everything it needs between ticks lives in `<state>/arbiter.json`, its
// actions in `<state>/arbiter.log`.
// ===========================================================================

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::probe::{self, ProbeRecord};
use super::{
    BurnMark, Clock, Decision, Down, Health, Held, HeldWindow, Pick, burn_condition,
    down_until_text, evaluate_with, held_out, provider_for,
};
use crate::config::{Config, ModelTier};
use crate::error::{Error, Result};
#[cfg(not(test))]
use crate::quota::credential::load_opencode_config;
use crate::quota::format::{self, DEFAULT_SWITCH};
use crate::quota::snapshot::{Level, QuotaSnapshot, state_dir};
use crate::quota::source;
use crate::schedule::now_ms;
use crate::server::{self, Endpoint, ServerSession};

const SCHEMA: u32 = 2;
/// How long a failed switch or patch is left alone before it is tried
/// again: the daemon ticks every 20 s, and a refusal that stands would
/// otherwise be re-asked three times a minute.
const BACKOFF_MS: i64 = 5 * 60 * 1000;
const LOG_MAX_BYTES: u64 = 512 * 1024;
/// A provider is marked down when at least this many of its failures
/// arrive within this window.
const FAILURE_THRESHOLD: u32 = 2;
const FAILURE_WINDOW_MS: i64 = 10 * 60 * 1000;
/// How long a provider stays out once marked down, unless told otherwise.
const DOWN_MS: i64 = 10 * 60 * 1000;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// What the arbiter remembers between ticks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, SessionState>,
    /// Providers crossed a limit and not yet recovered, by quota id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held: BTreeMap<String, Held>,
    /// Providers whose calls are failing (upstream limit, API down), out
    /// until `until_ms`. Fed by `arbiter fail` and by the failure inbox
    /// that the OpenCode plugin writes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub down: BTreeMap<String, Down>,
    /// Providers under a burn rule — their window resets soon and its
    /// quota is being used down first — by quota id, until the window
    /// refreshes or the provider is spent hard.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub burn: BTreeMap<String, BurnMark>,
    /// The last probe per provider — what `status` shows and what paces
    /// the next request. Probes only run while a provider is held.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub probe: BTreeMap<String, ProbeRecord>,
    /// The last agent-default patch that went through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patched: Option<Patched>,
    /// The last patch that failed, and when — to back off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_error: Option<FailedPatch>,
    /// What `agents.<id>.model` said in OpenCode's global config before the
    /// arbiter first replaced it, for `arbiter reset --restore-config`;
    /// `None` = the agent had no model of its own. Only agents whose setting
    /// was read are in here, so a restore never guesses.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restore: BTreeMap<String, Option<String>>,
    /// The previous tick, for `arbiter status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Last>,
}

/// One session, as far as switching it goes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    /// The model the session was last seen on, `provider/model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<String>,
    /// When it arrived on that model.
    #[serde(default)]
    pub seen_since_ms: i64,
    /// The model the arbiter — or the guard — last switched it to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at_ms: Option<i64>,
    /// A change made by hand is respected until this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_until_ms: Option<i64>,
    /// The last switch that failed, and when — to back off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SwitchError>,
    /// The model the user ran this session on, by quota provider — what it
    /// goes back to when that provider is the pick again. Recorded when the
    /// session is first seen and after a change made by hand; never from a
    /// switch of the arbiter's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preferred: BTreeMap<String, String>,
}

/// The last pass over the agents' defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patched {
    /// The pick it reconciled them with, `provider/model`.
    pub pick: String,
    /// What each agent's default is as a result: the pick's model, or the
    /// one it already had on the pick's provider.
    pub models: BTreeMap<String, String>,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedPatch {
    pub model: String,
    pub at_ms: i64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchError {
    pub at_ms: i64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<String>,
}

impl State {
    pub fn path() -> Result<PathBuf> {
        Ok(state_dir()?.join("arbiter.json"))
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    /// A missing file is a fresh start.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let state: State = serde_json::from_str(&text).map_err(|e| Error::InvalidInput {
            msg: format!("{}: {e}", path.display()),
        })?;
        // Written by a newer mdrv-oc: not ours to interpret.
        Ok(if state.schema > SCHEMA {
            Self::default()
        } else {
            state
        })
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path()?)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut copy = self.clone();
        copy.schema = SCHEMA;
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&copy).map_err(|e| Error::InvalidInput {
            msg: format!("serializing the arbiter state failed: {e}"),
        })?;
        fs::write(&tmp, text.as_bytes())?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// What one enforcement pass did.
#[derive(Debug, Default, PartialEq)]
pub struct TickReport {
    /// `(session id, from, to)` for every session switched.
    pub switched: Vec<(String, String, String)>,
    /// The `provider/model` the agents' default was patched to, when it
    /// changed.
    pub patched: Option<String>,
}

/// What `arbiter reset` did.
#[derive(Debug, Default, PartialEq)]
pub struct ResetReport {
    pub sessions_cleared: usize,
    /// The agents' defaults were put back.
    pub restored: bool,
    /// What went back, per agent: the model, or `None` = none of its own.
    pub put_back: BTreeMap<String, Option<String>>,
}

// ---------------------------------------------------------------------------
// The pass
// ---------------------------------------------------------------------------

/// One daemon pass: refresh what is due, decide, act. `routed` is the
/// guard's report of the same tick, so a session the guard just moved is
/// not mistaken for one moved by hand.
pub fn tick(cfg: &Config, routed: &[(String, String, String)]) -> Result<TickReport> {
    let ep = server::resolve_endpoint(None)?;
    let snapshots = refresh(cfg)?;
    let mut state = State::load()?;
    // Anything that saw a provider failing gets a word in first.
    drain_failures(&mut state, cfg)?;
    let result = apply(&mut state, &ep, cfg, &snapshots, routed, None);
    // Keep what was learned even when a call failed: the held-out set and
    // the manual overrides are worth as much next tick.
    state.save()?;
    result
}

/// Refetch the sources that are due; the rest come from the store.
pub fn refresh(cfg: &Config) -> Result<Vec<QuotaSnapshot>> {
    let sources = source::load(cfg, &crate::config::config_path()?)?;
    source::refresh_stale(&sources, cfg, true)
}

/// `refresh` without the requests: what the daemon's last pass left in the
/// store, staleness judged against now. For screens, which must never wait
/// on a provider.
pub fn refresh_offline(cfg: &Config) -> Result<Vec<QuotaSnapshot>> {
    let sources = source::load(cfg, &crate::config::config_path()?)?;
    source::stored_now(&sources, cfg)
}

/// Probe held providers: one minimal request per interval, to the first
/// due provider in id order. A success clears the mark — the provider is
/// back — a failure records the outcome and leaves the mark alone. The
/// `run` seam keeps tests off the network.
fn probe_tick(
    state: &mut State,
    cfg: &Config,
    clock: &Clock,
    run: &mut dyn FnMut(&Config, &str) -> probe::Outcome,
) {
    let interval = cfg.arbiter.probe_interval_secs;
    if interval == 0 {
        return;
    }
    let now = clock.at_ms;
    let due = state
        .down
        .iter()
        .filter(|(_, d)| d.until_ms > now)
        .find(|(id, _)| {
            let enabled = cfg
                .arbiter
                .providers
                .get(*id)
                .and_then(|p| p.probe.as_ref())
                .and_then(|p| p.enabled)
                .unwrap_or(true);
            enabled
                && state
                    .probe
                    .get(*id)
                    .is_none_or(|r| now - r.last_at_ms >= (interval as i64).saturating_mul(1000))
        })
        .map(|(id, _)| id.clone());
    let Some(id) = due else { return };
    let outcome = run(cfg, &id);
    state.probe.insert(
        id.clone(),
        ProbeRecord {
            last_at_ms: now,
            ok: outcome.ok,
            detail: outcome.detail.clone(),
        },
    );
    if outcome.ok {
        if let Some(d) = state.down.remove(&id) {
            log(
                clock,
                "probe",
                &id,
                &format!("ok — back in (was out: {})", d.reason),
            );
        }
    } else {
        log(clock, "probe", &id, &format!("fail: {}", outcome.detail));
    }
}

/// Decide at `now` (the wall clock when `None`) and act on it.
pub fn apply(
    state: &mut State,
    ep: &Endpoint,
    cfg: &Config,
    snapshots: &[QuotaSnapshot],
    routed: &[(String, String, String)],
    now: Option<i64>,
) -> Result<TickReport> {
    let arbiter = &cfg.arbiter;
    let now = now.unwrap_or_else(now_ms);
    let clock = Clock::at(arbiter, now)?;
    // Marks that have run their course are forgotten.
    state.down.retain(|_, d| d.until_ms > now);
    update_burn(state, arbiter, snapshots, &clock);
    // Recovery is proven, not assumed from the clock: one minimal request
    // per interval to a held provider; a success clears its mark before
    // the decision below is made.
    probe_tick(state, cfg, &clock, &mut |cfg, id| {
        probe::probe(cfg, id, true)
    });
    let decision = evaluate_with(
        arbiter,
        &clock,
        snapshots,
        &state.held,
        &state.down,
        &state.burn,
    );
    let mut report = TickReport::default();

    update_held(state, arbiter, &decision, snapshots, &clock);
    patch_defaults(state, ep, arbiter, &decision, &clock, &mut report);
    switch_sessions(
        state,
        ep,
        cfg,
        snapshots,
        routed,
        &decision,
        &clock,
        &mut report,
    )?;

    state.last = Some(Last {
        at_ms: now,
        schedule: decision.schedule.clone(),
        pick: decision.pick.as_ref().map(Pick::model_ref),
    });
    Ok(report)
}

/// Enter and leave burn marks. A rule enters while its window resets
/// within its hours and is still under its used percent; the mark then
/// holds until the window refreshes — its reset moved — or the provider
/// is spent hard or marked down. The used percent is not looked at again
/// on the way out: a window the burning itself pushes past the threshold
/// keeps burning instead of flapping at the line.
fn update_burn(
    state: &mut State,
    arbiter: &crate::config::ArbiterConfig,
    snapshots: &[QuotaSnapshot],
    clock: &Clock,
) {
    let now = clock.at_ms;
    // A mark outlives neither its provider nor its rule.
    state
        .burn
        .retain(|id, _| arbiter.providers.get(id).is_some_and(|p| p.burn.is_some()));
    for (id, prov) in &arbiter.providers {
        let Some(rule) = &prov.burn else {
            continue;
        };
        let snap = snapshots.iter().find(|s| &s.provider == id);
        let fresh =
            snap.is_some_and(|s| !s.stale && s.error.is_none() && s.fetched_at_ms.is_some());
        if let Some(mark) = state.burn.get(id) {
            let reset = snap
                .and_then(|s| s.windows.iter().find(|w| w.name == mark.window))
                .and_then(|w| w.resets_at_ms);
            // Refreshed once the reset it was entered against has passed,
            // or a fresh reading shows the window on a different reset —
            // or gone.
            let refreshed = now >= mark.reset_at_ms || (fresh && reset != Some(mark.reset_at_ms));
            let spent_hard = snap.is_some_and(|s| s.exhausted || s.level == Level::Stop)
                || breaker_down(state, id, now);
            if refreshed || spent_hard {
                state.burn.remove(id);
            }
        }
        // A provider the breaker has down, or that is switched off, does
        // not start a burn; it can once the mark has expired.
        if !state.burn.contains_key(id)
            && !breaker_down(state, id, now)
            && prov.enabled != Some(false)
            && let Some(mark) = snap.and_then(|s| burn_condition(rule, s, now))
        {
            state.burn.insert(id.clone(), mark);
        }
    }
}

/// Whether the breaker has `provider` down at `now` — an expired mark
/// does not count, whether or not the sweep has dropped it yet.
fn breaker_down(state: &State, provider: &str, now: i64) -> bool {
    state.down.get(provider).is_some_and(|d| d.until_ms > now)
}

/// Forget what the arbiter remembers — one session's history when
/// `session` is given. With `restore`, the agent defaults the arbiter
/// replaced go back to what its config had before the first patch.
pub fn reset(cfg: &Config, session: Option<&str>, restore: bool) -> Result<ResetReport> {
    let ep = restore
        .then(|| server::resolve_endpoint(None))
        .transpose()?;
    let report = reset_at(&State::path()?, ep.as_ref(), session, restore)?;
    if report.restored
        && let Ok(clock) = Clock::now(&cfg.arbiter)
    {
        let agents: Vec<&str> = report.put_back.keys().map(String::as_str).collect();
        log(
            &clock,
            "restore",
            "",
            &format!("agents {} back to what they were", agents.join(", ")),
        );
    }
    Ok(report)
}

pub fn reset_at(
    path: &Path,
    ep: Option<&Endpoint>,
    session: Option<&str>,
    restore: bool,
) -> Result<ResetReport> {
    let mut state = State::load_from(path)?;
    let mut report = ResetReport::default();
    let before = state.sessions.len();
    if let Some(id) = session {
        state.sessions.remove(id);
    } else {
        // The record of the defaults the arbiter replaced outlives a reset:
        // it is the only copy of what they were.
        let replaced = std::mem::take(&mut state.restore);
        state = State {
            restore: replaced,
            ..Default::default()
        };
    }
    report.sessions_cleared = before - state.sessions.len();
    if restore && !state.restore.is_empty() {
        let ep = ep.ok_or_else(|| Error::InvalidInput {
            msg: "no OpenCode server: cannot restore the agents' default model".into(),
        })?;
        server::set_agent_models(ep, &state.restore)?;
        state.patched = None;
        state.patch_error = None;
        report.put_back = std::mem::take(&mut state.restore);
        report.restored = true;
    }
    state.save_to(path)?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// arbiter switch: one session, moved by hand or onto the current pick
// ---------------------------------------------------------------------------

/// What `arbiter switch` did.
#[derive(Debug, PartialEq)]
pub struct SwitchReport {
    pub session: String,
    pub from: String,
    pub to: String,
    /// `false` when the session already ran the target.
    pub moved: bool,
    pub detail: String,
}

/// Move one session to another allowlisted model — explicitly (`--to`),
/// or to whatever the policy currently picks (no `--to`). This is the entry
/// the OpenCode plugin and agents use, and it is idempotent: a session
/// already on the target is left alone. Without `--session` the active
/// session of the caller's working directory is inferred.
pub fn switch_to(
    cfg: &Config,
    to: Option<&str>,
    session: Option<&str>,
    reason: Option<&str>,
) -> Result<SwitchReport> {
    let ep = server::resolve_endpoint(None)?;
    // Only the auto pick needs the providers' readings; an explicit target
    // moves without asking them anything.
    let snapshots = if to.is_none() {
        refresh(cfg)?
    } else {
        Vec::new()
    };
    switch_to_ep(
        &ep,
        &State::path()?,
        cfg,
        to,
        session,
        reason,
        now_ms(),
        &snapshots,
    )
}

#[allow(clippy::too_many_arguments)]
fn switch_to_ep(
    ep: &Endpoint,
    path: &Path,
    cfg: &Config,
    to: Option<&str>,
    session: Option<&str>,
    reason: Option<&str>,
    now: i64,
    snapshots: &[QuotaSnapshot],
) -> Result<SwitchReport> {
    let mut state = State::load_from(path)?;
    // The caller's `now` is authoritative — the tick passes its tick
    // clock, the CLI the wall clock — so tests can pin time.
    let clock = Clock::at(&cfg.arbiter, now)?;

    // The target: explicit and allowlisted, or the policy's current pick.
    let (switch_provider, model, detail);
    match to {
        Some(text) => {
            let Some((provider, model_id)) = text.split_once('/') else {
                return Err(Error::InvalidInput {
                    msg: format!("expected PROVIDER/MODEL, got {text:?}"),
                });
            };
            let Some((_, _, rule)) = provider_for(&cfg.arbiter, provider, model_id) else {
                return Err(Error::InvalidInput {
                    msg: format!("{provider}/{model_id} is not in the arbiter's allowlist"),
                });
            };
            if rule.tier == crate::config::ModelTier::Flagship {
                return Err(Error::InvalidInput {
                    msg: format!("{provider}/{model_id} is flagship — switch to it by hand"),
                });
            }
            switch_provider = provider.to_owned();
            model = model_id.to_owned();
            detail = reason
                .map(str::to_owned)
                .unwrap_or_else(|| "switched by `mdrv-oc arbiter switch`".to_owned());
        }
        None => {
            let inbox = path.with_file_name("arbiter-failures.jsonl");
            drain_failures_from(&inbox, &mut state, cfg, &clock, now)?;
            update_burn(&mut state, &cfg.arbiter, snapshots, &clock);
            let decision = evaluate_with(
                &cfg.arbiter,
                &clock,
                snapshots,
                &state.held,
                &state.down,
                &state.burn,
            );
            let Some(pick) = &decision.pick else {
                return Err(Error::InvalidInput {
                    msg: "no provider qualifies right now — see `arbiter explain`".into(),
                });
            };
            switch_provider = pick.switch_provider.clone();
            model = pick.model.clone();
            detail = reason
                .map(str::to_owned)
                .unwrap_or_else(|| soft_reason(&decision, &format!("{switch_provider}/{model}")));
        }
    }
    let target = format!("{switch_provider}/{model}");

    // The session: named (id or unique prefix) or the caller's active one.
    let listing = server::sessions(ep, 100)?;
    let chosen: &ServerSession = match session {
        Some(id) => {
            let matches: Vec<&ServerSession> = listing
                .iter()
                .filter(|s| s.id == id || s.id.starts_with(id))
                .collect();
            match matches.as_slice() {
                [one] => one,
                [] => {
                    return Err(Error::InvalidInput {
                        msg: format!("no session matches {id:?}"),
                    });
                }
                _ => {
                    let ids: Vec<&str> = matches.iter().map(|s| s.id.as_str()).collect();
                    return Err(Error::InvalidInput {
                        msg: format!("several sessions match {id:?}: {}", ids.join(", ")),
                    });
                }
            }
        }
        None => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let active: std::collections::BTreeSet<String> =
                server::active_session_ids(ep)?.into_iter().collect();
            let matches: Vec<&ServerSession> = listing
                .iter()
                .filter(|s| {
                    s.parent_id.is_none()
                        && active.contains(&s.id)
                        && s.directory.as_deref() == Some(cwd.to_string_lossy().as_ref())
                })
                .collect();
            match matches.as_slice() {
                [one] => one,
                [] => {
                    return Err(Error::InvalidInput {
                        msg: "no active session runs in this directory — pass --session".into(),
                    });
                }
                _ => {
                    let ids: Vec<&str> = matches.iter().map(|s| s.id.as_str()).collect();
                    return Err(Error::InvalidInput {
                        msg: format!(
                            "several active sessions run in this directory: {} — pass --session",
                            ids.join(", ")
                        ),
                    });
                }
            }
        }
    };
    if chosen.parent_id.is_some() {
        return Err(Error::InvalidInput {
            msg: format!(
                "session {} is a subagent; the arbiter leaves those to their parent",
                chosen.id
            ),
        });
    }
    let current = chosen
        .model
        .as_ref()
        .map(|m| format!("{}/{}", m.provider, m.id))
        .ok_or_else(|| Error::InvalidInput {
            msg: format!("session {} has no model to switch from", chosen.id),
        })?;
    if current == target {
        return Ok(SwitchReport {
            session: chosen.id.clone(),
            from: current,
            to: target,
            moved: false,
            detail: "already there".into(),
        });
    }

    server::switch_model(ep, &chosen.id, &switch_provider, &model)?;
    let blank = QuotaSnapshot::empty(
        &pick_quota_id(&cfg.arbiter, &switch_provider),
        &switch_provider,
    );
    let leaving = snapshots
        .iter()
        .find(|s| s.provider == pick_quota_id(&cfg.arbiter, &switch_provider))
        .unwrap_or(&blank);
    let text = notice(cfg, &current, &target, &detail, None, leaving, now);
    let _ = server::synthetic(ep, &chosen.id, &text);

    let entry = state.sessions.entry(chosen.id.clone()).or_default();
    entry.seen = Some(target.clone());
    entry.seen_since_ms = now;
    entry.applied = Some(target.clone());
    entry.applied_at_ms = Some(now);
    entry.error = None;
    state.save_to(path)?;
    log(
        &clock,
        "switch",
        &chosen.id,
        &format!("{current} → {target} ({detail})"),
    );
    Ok(SwitchReport {
        session: chosen.id.clone(),
        from: current,
        to: target,
        moved: true,
        detail,
    })
}

/// The quota id an OpenCode provider id is known as: itself, or the
/// provider whose `switch_provider` spells it.
fn pick_quota_id(cfg: &crate::config::ArbiterConfig, switch_provider: &str) -> String {
    canonical_provider(cfg, switch_provider)
        .unwrap_or(switch_provider)
        .to_owned()
}

/// Map an OpenCode provider id to the arbiter's quota id. `zai-coding-sleev`
/// is the OpenCode id of the `zai-coding-plan` quota, and failure reports
/// (the plugin's inbox lines) name the OpenCode id.
fn canonical_provider<'a>(cfg: &'a crate::config::ArbiterConfig, id: &'a str) -> Option<&'a str> {
    if cfg.providers.contains_key(id) {
        return Some(id);
    }
    cfg.providers
        .iter()
        .find(|(_, p)| p.switch_provider.as_deref() == Some(id))
        .map(|(key, _)| key.as_str())
}

// ---------------------------------------------------------------------------
// Circuit breaker: providers whose calls fail
// ---------------------------------------------------------------------------

/// One reported failure: one line of `<state>/arbiter-failures.jsonl`,
/// written by the OpenCode plugin (phase 2) or any observer.
#[derive(Debug, Deserialize)]
struct FailureLine {
    provider: String,
    at_ms: Option<i64>,
    error: Option<String>,
}

/// What `arbiter fail` did.
#[derive(Debug, Default, PartialEq)]
pub struct MarkReport {
    pub provider: String,
    /// `true` when the provider is (still) marked down after the call.
    pub down: bool,
    pub until_ms: Option<i64>,
    /// With `clear`: a mark was actually removed.
    pub cleared: bool,
}

/// Take a provider out by hand — the moment retries start failing, before
/// any usage endpoint can say so. `clear` puts it back in.
pub fn mark_down(
    cfg: &Config,
    provider: &str,
    minutes: Option<i64>,
    probe: bool,
    reason: Option<String>,
    clear: bool,
) -> Result<MarkReport> {
    mark_down_at(
        &State::path()?,
        &cfg.arbiter,
        provider,
        minutes,
        probe,
        reason,
        clear,
    )
}

pub fn mark_down_at(
    path: &Path,
    arbiter: &crate::config::ArbiterConfig,
    provider: &str,
    minutes: Option<i64>,
    probe: bool,
    reason: Option<String>,
    clear: bool,
) -> Result<MarkReport> {
    if !arbiter.providers.contains_key(provider) {
        return Err(Error::InvalidInput {
            msg: format!("no [arbiter.providers.{provider}] entry"),
        });
    }
    let mut state = State::load_from(path)?;
    let now = now_ms();
    let clock = Clock::now(arbiter)?;
    let report = if clear {
        let removed = state.down.remove(provider).is_some();
        if removed {
            log(&clock, "up", provider, "mark removed by hand");
        }
        MarkReport {
            provider: provider.to_owned(),
            down: false,
            until_ms: None,
            cleared: removed,
        }
    } else {
        let until = if probe {
            // No clock to wait for: the mark ends when a probe succeeds.
            i64::MAX
        } else {
            now + minutes.unwrap_or(DOWN_MS / 60_000) * 60_000
        };
        let reason = reason.unwrap_or_else(|| "marked down by hand".into());
        let entry = state
            .down
            .entry(provider.to_owned())
            .or_insert_with(|| Down {
                at_ms: now,
                until_ms: until,
                reason: reason.clone(),
            });
        entry.until_ms = entry.until_ms.max(until);
        entry.reason = reason.clone();
        log(
            &clock,
            "down",
            provider,
            &format!("until {}: {reason}", down_until_text(until, &clock)),
        );
        MarkReport {
            provider: provider.to_owned(),
            down: true,
            until_ms: Some(entry.until_ms),
            cleared: false,
        }
    };
    state.save_to(path)?;
    Ok(report)
}

/// Drain `<state>/arbiter-failures.jsonl`: enough recent failures for a
/// provider trip the breaker, and the file is emptied either way, so a
/// failure is counted once.
fn drain_failures(state: &mut State, cfg: &Config) -> Result<()> {
    let path = State::path()?.with_file_name("arbiter-failures.jsonl");
    let now = now_ms();
    let clock = Clock::now(&cfg.arbiter)?;
    drain_failures_from(&path, state, cfg, &clock, now)
}

fn drain_failures_from(
    path: &Path,
    state: &mut State,
    cfg: &Config,
    clock: &Clock,
    now: i64,
) -> Result<()> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    fs::write(path, b"")?;
    let mut hits: BTreeMap<String, u32> = BTreeMap::new();
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let Ok(line) = serde_json::from_str::<FailureLine>(line) else {
            continue;
        };
        let Some(id) = canonical_provider(&cfg.arbiter, &line.provider) else {
            continue;
        };
        let id = id.to_owned();
        let at = line.at_ms.unwrap_or(now);
        if now.saturating_sub(at) > FAILURE_WINDOW_MS {
            continue;
        }
        *hits.entry(id.clone()).or_insert(0) += 1;
        if let Some(error) = line.error {
            last.insert(id, error);
        }
    }
    for (id, hits) in hits {
        if hits < FAILURE_THRESHOLD {
            continue;
        }
        let reason = match last.get(&id) {
            Some(error) => {
                let head: String = error.chars().take(120).collect();
                let ellipsis = if error.chars().count() > 120 {
                    "…"
                } else {
                    ""
                };
                format!("{hits} failures in the last 10 minutes: {head}{ellipsis}")
            }
            None => format!("{hits} failures in the last 10 minutes"),
        };
        let until = now + DOWN_MS;
        let entry = state
            .down
            .entry(id.clone())
            .and_modify(|d| {
                d.until_ms = d.until_ms.max(until);
                d.reason = reason.clone();
            })
            .or_insert_with(|| Down {
                at_ms: now,
                until_ms: until,
                reason: reason.clone(),
            });
        log(
            clock,
            "down",
            &id,
            &format!(
                "until {}: {reason}",
                clock.stamp(entry.until_ms).unwrap_or_default()
            ),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Held-out bookkeeping
// ---------------------------------------------------------------------------

/// Providers that crossed a limit join the held-out set; those whose
/// windows recovered leave it.
fn update_held(
    state: &mut State,
    cfg: &crate::config::ArbiterConfig,
    decision: &Decision,
    snapshots: &[QuotaSnapshot],
    clock: &Clock,
) {
    state.held.retain(|id, held| {
        let snapshot = snapshots.iter().find(|s| s.provider == *id);
        let keep = cfg.providers.contains_key(id) && held_out(held, snapshot, cfg.resume_pct);
        if !keep {
            log(clock, "released", id, "windows recovered");
        }
        keep
    });
    for candidate in &decision.candidates {
        if candidate.health != Health::Spent || candidate.held {
            continue;
        }
        let crossed: Vec<HeldWindow> = candidate
            .windows
            .iter()
            .filter(|w| !w.ok)
            .map(|w| HeldWindow {
                name: w.name.clone(),
                resets_at_ms: w.resets_at_ms,
            })
            .collect();
        // Exhausted, or at the guard's stop level, with no window over a
        // limit: the reading alone says so, and will say when it stops.
        if crossed.is_empty() {
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) =
            state.held.entry(candidate.provider.clone())
        {
            log(
                clock,
                "held",
                &candidate.provider,
                &candidate.reasons.join("; "),
            );
            entry.insert(Held {
                since_ms: clock.at_ms,
                windows: crossed,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// New sessions: the agents' default model
// ---------------------------------------------------------------------------

/// `PATCH /api/experimental/config` writes the global OpenCode config, so
/// the last pick stays in place when the arbiter stops — new sessions keep
/// starting on a good model. The arbiter moves agents between providers,
/// not between a provider's models: an agent already on the pick's
/// provider keeps the model it has there (the flagship included — that is
/// the user's choice, not a pick), and one moved away gets its own model
/// back when the provider is the pick again. Whatever it replaces is
/// remembered, and `arbiter reset --restore-config` puts it back.
fn patch_defaults(
    state: &mut State,
    ep: &Endpoint,
    cfg: &crate::config::ArbiterConfig,
    decision: &Decision,
    clock: &Clock,
    report: &mut TickReport,
) {
    if cfg.agents.is_empty() {
        return;
    }
    let Some(pick) = decision.pick.as_ref() else {
        return;
    };
    let model = pick.model_ref();
    let now = clock.at_ms;
    if state.patched.as_ref().is_some_and(|p| p.pick == model) {
        return;
    }
    let failed_recently = state
        .patch_error
        .as_ref()
        .is_some_and(|f| f.model == model && now.saturating_sub(f.at_ms) < BACKOFF_MS);
    if failed_recently {
        return;
    }
    // What each agent should default to: the model it already has on the
    // pick's provider; else the one it had there before the arbiter moved
    // it away; else the pick's.
    let on_disk = agent_models_on_disk(&cfg.agents);
    let on_provider = |m: &str| own_model(cfg, &pick.provider, m).is_some();
    let mut models = BTreeMap::new();
    let mut targets: BTreeMap<String, Option<String>> = BTreeMap::new();
    for agent in &cfg.agents {
        let current = on_disk
            .as_ref()
            .and_then(|disk| disk.get(agent))
            .and_then(Option::as_deref);
        let target = if let Some(m) = current
            && on_provider(m)
        {
            m.to_owned()
        } else if let Some(m) = state.restore.get(agent).and_then(Option::as_deref)
            && on_provider(m)
        {
            m.to_owned()
        } else {
            model.clone()
        };
        if Some(target.as_str()) != current {
            targets.insert(agent.clone(), Some(target.clone()));
        }
        models.insert(agent.clone(), target);
    }
    if targets.is_empty() {
        // Nothing to ask: every agent already defaults to what the pick
        // allows — but it counts as reconciled with this pick.
        state.patched = Some(Patched {
            pick: model,
            models,
            at_ms: now,
        });
        return;
    }
    // What the patch is about to replace; remembered only if it goes
    // through, and never over what an earlier patch replaced.
    let replaced: BTreeMap<String, Option<String>> = on_disk
        .as_ref()
        .map(|disk| {
            targets
                .keys()
                .filter(|agent| !state.restore.contains_key(*agent))
                .filter_map(|agent| Some((agent.clone(), disk.get(agent)?.clone())))
                .collect()
        })
        .unwrap_or_default();
    match server::set_agent_models(ep, &targets) {
        Ok(()) => {
            let agents: Vec<&str> = targets.keys().map(String::as_str).collect();
            let burning = pick
                .burn
                .as_deref()
                .map(|w| format!(" (burn: {w} window)"))
                .unwrap_or_default();
            log(
                clock,
                "patch",
                "",
                &format!("agents {} → {model}{burning}", agents.join(", ")),
            );
            state.restore.extend(replaced);
            state.patched = Some(Patched {
                pick: model.clone(),
                models,
                at_ms: now,
            });
            state.patch_error = None;
            report.patched = Some(model);
        }
        Err(e) => {
            complain(format!(
                "patching the agents' default model to {model} failed: {e}"
            ));
            state.patch_error = Some(FailedPatch {
                model,
                at_ms: now,
                error: e.to_string(),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Running sessions
// ---------------------------------------------------------------------------

/// The `agents.<id>.model` the global OpenCode config has now, per agent —
/// `None` for an agent without a model of its own. `None` for the whole
/// map when the file cannot be read: then no agent is left alone and
/// nothing is remembered, so a restore leaves them alone rather than
/// guess.
fn agent_models_on_disk(agents: &[String]) -> Option<BTreeMap<String, Option<String>>> {
    let config = on_disk_config()?;
    let configured = config.get("agents");
    Some(
        agents
            .iter()
            .map(|agent| {
                let model = configured
                    .and_then(|a| a.get(agent))
                    .and_then(|a| a.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                (agent.clone(), model)
            })
            .collect(),
    )
}

/// OpenCode's global config as it is on disk. Tests say what it holds.
fn on_disk_config() -> Option<Value> {
    #[cfg(not(test))]
    {
        load_opencode_config()
    }
    #[cfg(test)]
    {
        ON_DISK.with(|cell| cell.borrow().clone())
    }
}

/// The model in `provider/model` when it is one the provider has in the
/// allowlist, whatever its tier.
fn own_model<'a>(
    cfg: &crate::config::ArbiterConfig,
    provider: &str,
    model: &'a str,
) -> Option<&'a str> {
    let (oc_provider, id) = model.split_once('/')?;
    let (found, _, _) = provider_for(cfg, oc_provider, id)?;
    (found == provider).then_some(id)
}

#[cfg(test)]
thread_local! {
    /// What `on_disk_config()` answers in the running test.
    static ON_DISK: std::cell::RefCell<Option<Value>> =
        const { std::cell::RefCell::new(None) };
}

/// The model a session gets on the pick's provider: the one the user ran
/// it on there, when the allowlist still has it; else the provider's
/// default.
fn target_model(entry: &SessionState, cfg: &crate::config::ArbiterConfig, pick: &Pick) -> String {
    entry
        .preferred
        .get(&pick.provider)
        .filter(|model| model_allowed(cfg, &pick.provider, model))
        .cloned()
        .unwrap_or_else(|| pick.model.clone())
}

fn model_allowed(cfg: &crate::config::ArbiterConfig, provider: &str, model: &str) -> bool {
    cfg.providers
        .get(provider)
        .is_some_and(|p| p.models.iter().any(|rule| rule.id == model))
}

#[allow(clippy::too_many_arguments)]
fn switch_sessions(
    state: &mut State,
    ep: &Endpoint,
    cfg: &Config,
    snapshots: &[QuotaSnapshot],
    routed: &[(String, String, String)],
    decision: &Decision,
    clock: &Clock,
    report: &mut TickReport,
) -> Result<()> {
    let arbiter = &cfg.arbiter;
    let now = clock.at_ms;
    let sessions = server::sessions(ep, 100)?;
    let active: BTreeSet<String> = server::active_session_ids(ep)?.into_iter().collect();

    for session in &sessions {
        // Subagents follow their parent; a session that is not running
        // has nothing to move.
        if session.parent_id.is_some() || !active.contains(&session.id) {
            continue;
        }
        let Some(model) = &session.model else {
            continue;
        };
        let current = format!("{}/{}", model.provider, model.id);
        let Some((id, _, rule)) = provider_for(arbiter, &model.provider, &model.id) else {
            continue;
        };
        let change = observe(
            state,
            &session.id,
            &current,
            routed,
            now,
            arbiter.manual_cooldown_secs,
            clock,
        );
        // Wherever the user put it is where it goes back to on that provider.
        if matches!(change, Change::First | Change::Manual)
            && let Some(entry) = state.sessions.get_mut(&session.id)
        {
            entry.preferred.insert(id.to_owned(), model.id.clone());
        }
        let Some(pick) = decision.pick.as_ref() else {
            continue;
        };
        let Some(candidate) = decision.candidate(id) else {
            continue;
        };
        let model_id = target_model(&state.sessions[&session.id], arbiter, pick);
        let target = format!("{}/{}", pick.switch_provider, model_id);
        let (hard, reason) = match candidate.health {
            Health::Spent | Health::Off => (true, candidate.reasons.join("; ")),
            Health::Unknown => continue,
            Health::Ok => {
                if rule.tier == ModelTier::Flagship || candidate.short || target == current {
                    continue;
                }
                (false, soft_reason(decision, &target))
            }
        };
        let entry = &state.sessions[&session.id];
        let manual = entry.manual_until_ms.is_some_and(|until| until > now);
        let settled = entry.applied_at_ms.unwrap_or(0).max(entry.seen_since_ms);
        let failed_recently = entry
            .error
            .as_ref()
            .is_some_and(|e| now.saturating_sub(e.at_ms) < BACKOFF_MS);
        if manual || failed_recently {
            continue;
        }
        if !hard && now.saturating_sub(settled) < arbiter.min_stay_secs as i64 * 1000 {
            continue;
        }

        match server::switch_model(ep, &session.id, &pick.switch_provider, &model_id) {
            Ok(()) => {
                let blank = QuotaSnapshot::empty(&pick.provider, &pick.provider);
                let leaving = snapshots
                    .iter()
                    .find(|s| s.provider == id)
                    .unwrap_or(&blank);
                let notice = notice(
                    cfg,
                    &current,
                    &target,
                    &reason,
                    decision.schedule.as_deref(),
                    leaving,
                    now,
                );
                let _ = server::synthetic(ep, &session.id, &notice);
                if let Some(entry) = state.sessions.get_mut(&session.id) {
                    entry.applied = Some(target.clone());
                    entry.applied_at_ms = Some(now);
                    entry.error = None;
                }
                log(
                    clock,
                    "switch",
                    &session.id,
                    &format!("{current} → {target} ({reason})"),
                );
                report
                    .switched
                    .push((session.id.clone(), current.clone(), target));
            }
            Err(e) => {
                complain(format!(
                    "switching session {} from {current} to {target} failed: {e}",
                    session.id
                ));
                if let Some(entry) = state.sessions.get_mut(&session.id) {
                    entry.error = Some(SwitchError {
                        at_ms: now,
                        error: e.to_string(),
                    });
                }
            }
        }
    }

    // Sessions gone from the listing (or a hundred sessions back) are
    // forgotten; their history would only be wrong.
    let listed: BTreeSet<String> = sessions.iter().map(|s| s.id.clone()).collect();
    state.sessions.retain(|id, _| listed.contains(id));
    Ok(())
}

/// How a session came to run on the model it does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Still what it was last tick.
    Same,
    /// Seen for the first time: wherever it runs is where it was put.
    First,
    /// The arbiter's own switch landed.
    Landed,
    /// The guard moved it.
    ByGuard,
    /// Neither the arbiter nor the guard: the user did.
    Manual,
}

/// Bring a session's record up to date with the model it now runs on.
fn observe(
    state: &mut State,
    session_id: &str,
    current: &str,
    routed: &[(String, String, String)],
    now: i64,
    cooldown_secs: u64,
    clock: &Clock,
) -> Change {
    let entry = state.sessions.entry(session_id.to_owned()).or_default();
    if entry.seen.as_deref() == Some(current) {
        return Change::Same;
    }
    let by_guard = routed.iter().any(|(id, _, target)| {
        id == session_id && (target == current || current.ends_with(&format!("/{target}")))
    });
    let change = if entry.applied.as_deref() == Some(current) {
        // The arbiter's own switch landed; `applied_at_ms` stays.
        Change::Landed
    } else if by_guard {
        entry.applied = Some(current.to_owned());
        entry.applied_at_ms = Some(now);
        entry.manual_until_ms = None;
        Change::ByGuard
    } else if let Some(previous) = entry.seen.clone() {
        // Neither the arbiter nor the guard moved it: the user did.
        let until = now + cooldown_secs as i64 * 1000;
        entry.manual_until_ms = Some(until);
        entry.applied = None;
        log(
            clock,
            "manual",
            session_id,
            &format!(
                "{previous} → {current}; respected until {}",
                clock.stamp(until).unwrap_or_default()
            ),
        );
        Change::Manual
    } else {
        Change::First
    };
    entry.seen = Some(current.to_owned());
    entry.seen_since_ms = now;
    entry.error = None;
    change
}

/// Why a healthy session is moved anyway: the schedule changed its mind.
fn soft_reason(decision: &Decision, target: &str) -> String {
    match &decision.schedule {
        Some(name) => format!("the {name} schedule favours {target}"),
        None => format!("no schedule entry covers this time; falling back to {target}"),
    }
}

/// The notice a switched session is given, from `[quota.format] switch`.
/// `leaving` is the quota of the provider it is taken off, for the
/// template's placeholders.
fn notice(
    cfg: &Config,
    from: &str,
    to: &str,
    reason: &str,
    schedule: Option<&str>,
    leaving: &QuotaSnapshot,
    now: i64,
) -> String {
    let template = cfg.quota.format.get("switch").unwrap_or(DEFAULT_SWITCH);
    format::render_with(
        template,
        leaving,
        now,
        false,
        &[
            ("from", from),
            ("to", to),
            ("reason", reason),
            ("schedule", schedule.unwrap_or("none")),
        ],
    )
}

// ---------------------------------------------------------------------------
// The log
// ---------------------------------------------------------------------------

/// Append one action to `<state>/arbiter.log`. Silent under `cargo test`,
/// where there is no state directory to write to.
fn log(clock: &Clock, kind: &str, session_id: &str, detail: &str) {
    if cfg!(test) {
        return;
    }
    if let Ok(dir) = state_dir() {
        let _ = log_action_at(
            &dir.join("arbiter.log"),
            &clock.stamp(clock.at_ms).unwrap_or_default(),
            kind,
            session_id,
            detail,
        );
    }
}

/// One line, `<local time>\t<kind>\t<session>\t<detail>`, rotated at
/// 512 KiB to `arbiter.log.1`.
pub fn log_action_at(
    path: &Path,
    stamp: &str,
    kind: &str,
    session_id: &str,
    detail: &str,
) -> std::io::Result<()> {
    if let Ok(meta) = fs::metadata(path)
        && meta.len() >= LOG_MAX_BYTES
    {
        let _ = fs::rename(path, path.with_extension("log.1"));
    }
    let clean = |text: &str| text.replace(['\t', '\n', '\r'], " ");
    let line = format!(
        "{}\t{}\t{}\t{}\n",
        stamp,
        clean(kind),
        clean(session_id),
        clean(detail)
    );
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

/// The last `n` log lines: `(time, kind, session, detail)`, oldest first.
pub fn read_log(n: usize) -> Vec<(String, String, String, String)> {
    let Ok(dir) = state_dir() else {
        return Vec::new();
    };
    read_log_from(&dir.join("arbiter.log"), n)
}

pub fn read_log_from(path: &Path, n: usize) -> Vec<(String, String, String, String)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\t');
            Some((
                fields.next()?.to_owned(),
                fields.next()?.to_owned(),
                fields.next()?.to_owned(),
                fields.next().unwrap_or_default().to_owned(),
            ))
        })
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// A failure that is worth a line on the daemon's stderr, but not a
/// panic: the next tick tries again.
fn complain(message: String) {
    if !cfg!(test) {
        eprintln!("mdrv-oc: arbiter: {message}");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Weekday;
    use crate::quota::snapshot::{Level, WindowStat};
    use crate::testutil::MockServer;
    use pretty_assertions::assert_eq;

    /// 2027-01-01 23:00 WIB, a Friday (2027-01-01T16:00:00Z).
    const NOW: i64 = 1_798_819_200_000;
    const RESET: i64 = NOW + 3_600_000;
    const MIN: i64 = 60_000;
    const ACTIVE: &str = r#"{"data":{"ses_1":{"type":"running"}}}"#;
    const ZAI_FLASH: &str = "zai-coding-sleev/glm-5.3-flash";
    const ZALERIS: &str = "zaleris/deepseek-v4.1-flash-1214";

    fn config(top: &str) -> Config {
        let text = format!(
            r#"
[arbiter]
enabled = true
timezone = "Asia/Jakarta"
manual_cooldown_secs = 1800
min_stay_secs = 600
{top}

[arbiter.providers.zai-coding-plan]
switch_provider = "zai-coding-sleev"
models = [{{ id = "glm-5.3-flash" }}, {{ id = "glm-5.4", tier = "flagship" }}]

[arbiter.providers.zaleris]
models = [{{ id = "deepseek-v4.1-flash-1214" }}]

[arbiter.providers.openkodo]
models = [{{ id = "deepseek-v4.1-flash-1214" }}]

[arbiter.providers.routerplus]
models = [{{ id = "deepseek-v4.1-flash-1214" }}]

[[arbiter.schedule]]
name = "all"
from = "00:00"
to = "24:00"
order = ["zaleris", "zai-coding-plan", "openkodo", "routerplus"]
"#
        );
        Config::parse(&text, Path::new("/nowhere/mdrv-oc/config.toml")).unwrap()
    }

    fn snap(provider: &str, windows: &[(&str, f64)]) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty(provider, provider);
        s.fetched_at_ms = Some(NOW - 60_000);
        s.stale = false;
        s.windows = windows
            .iter()
            .map(|&(name, pct)| WindowStat {
                name: name.into(),
                used_pct: pct,
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                resets_at_ms: Some(RESET),
                primary: true,
                level: Level::Ok,
                display: false,
            })
            .collect();
        s.level = Level::Ok;
        s
    }

    fn healthy() -> Vec<QuotaSnapshot> {
        vec![
            snap("zai-coding-plan", &[("daily", 40.0)]),
            snap("zaleris", &[("daily", 20.0)]),
        ]
    }

    fn spent() -> Vec<QuotaSnapshot> {
        vec![
            snap("zai-coding-plan", &[("daily", 96.0)]),
            snap("zaleris", &[("daily", 20.0)]),
        ]
    }

    fn session_row(id: &str, provider: &str, model: &str, parent: Option<&str>) -> String {
        let parent = parent
            .map(|p| format!("\"{p}\""))
            .unwrap_or_else(|| "null".into());
        format!(
            r#"{{"id":"{id}","title":"t","model":{{"providerID":"{provider}","id":"{model}"}},"parentID":{parent}}}"#
        )
    }

    fn listing(rows: &[String]) -> String {
        format!(r#"{{"data":[{}]}}"#, rows.join(","))
    }

    fn on(provider: &str, model: &str) -> String {
        session_row("ses_1", provider, model, None)
    }

    fn mock_with(sessions: &str, active: &str, extra: &[(&str, &str, &str)]) -> MockServer {
        // Later entries win: a test overrides a default answer by repeating
        // its `METHOD path`.
        let mut items: Vec<(String, String, String)> = [
            ("GET /api/session/active", "200 OK", active),
            ("GET /api/session", "200 OK", sessions),
            ("POST /api/session/ses_1/synthetic", "200 OK", "{}"),
            ("POST /api/session/ses_1/model", "200 OK", "{}"),
        ]
        .iter()
        .chain(extra)
        .map(|(m, s, b)| (m.to_string(), s.to_string(), b.to_string()))
        .collect();
        let mut seen = BTreeSet::new();
        items = items
            .into_iter()
            .rev()
            .filter(|(key, _, _)| seen.insert(key.clone()))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        MockServer::with_routes(items, &[])
    }

    fn ep(mock: &MockServer) -> Endpoint {
        Endpoint {
            base: mock.url(""),
            password: None,
        }
    }

    fn hits(mock: &MockServer, needle: &str) -> usize {
        mock.requests()
            .iter()
            .filter(|r| r.contains(needle))
            .count()
    }

    fn body_of(mock: &MockServer, needle: &str) -> String {
        mock.requests()
            .into_iter()
            .find(|r| r.contains(needle))
            .expect("request was made")
    }

    fn last_body_of(mock: &MockServer, needle: &str) -> String {
        mock.requests()
            .into_iter()
            .rev()
            .find(|r| r.contains(needle))
            .expect("request was made")
    }

    fn scratch(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("mdrv-oc-arbiter-{name}-{}-{n}", std::process::id()))
    }

    /// Says what OpenCode's global config holds on disk until this guard is
    /// dropped; `None` = the file cannot be read.
    fn on_disk(config: Option<Value>) -> impl Drop {
        ON_DISK.with(|cell| *cell.borrow_mut() = config);
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                ON_DISK.with(|cell| *cell.borrow_mut() = None);
            }
        }
        Clear
    }

    fn apply_at(
        state: &mut State,
        mock: &MockServer,
        cfg: &Config,
        snapshots: &[QuotaSnapshot],
        routed: &[(String, String, String)],
        at_ms: i64,
    ) -> TickReport {
        apply(state, &ep(mock), cfg, snapshots, routed, Some(at_ms)).unwrap()
    }

    // -- running sessions ---------------------------------------------------

    #[test]
    fn a_healthy_session_moves_only_after_min_stay() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();

        // Just seen: nothing before min_stay_secs are up on the model.
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert!(report.switched.is_empty());
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 5 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 0);

        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 11 * MIN);
        assert_eq!(
            report.switched,
            [("ses_1".to_owned(), ZAI_FLASH.to_owned(), ZALERIS.to_owned())]
        );
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        let notice = body_of(&mock, "post /api/session/ses_1/synthetic");
        assert!(
            notice.contains(&format!(
                "your model was switched from {ZAI_FLASH} to {ZALERIS} (the all schedule favours {ZALERIS})"
            )),
            "notice: {notice}"
        );
        let entry = &state.sessions["ses_1"];
        assert_eq!(entry.applied.as_deref(), Some(ZALERIS));
        assert_eq!(entry.applied_at_ms, Some(NOW + 11 * MIN));
        assert_eq!(entry.manual_until_ms, None);
    }

    #[test]
    fn the_arbiters_own_switch_landing_is_not_a_manual_change() {
        let cfg = config("");
        let mut state = State::default();
        let before = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        apply_at(&mut state, &before, &cfg, &healthy(), &[], NOW);
        apply_at(&mut state, &before, &cfg, &healthy(), &[], NOW + 11 * MIN);

        // OpenCode now reports the session on the model the arbiter chose.
        let after = mock_with(
            &listing(&[on("zaleris", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[],
        );
        let report = apply_at(&mut state, &after, &cfg, &healthy(), &[], NOW + 12 * MIN);
        assert!(report.switched.is_empty());
        assert_eq!(hits(&after, "post /api/session/ses_1"), 0);
        let entry = &state.sessions["ses_1"];
        assert_eq!(entry.seen.as_deref(), Some(ZALERIS));
        assert_eq!(entry.seen_since_ms, NOW + 12 * MIN);
        assert_eq!(
            entry.applied_at_ms,
            Some(NOW + 11 * MIN),
            "kept: min stay counts from the switch"
        );
        assert_eq!(entry.manual_until_ms, None);
    }

    #[test]
    fn a_spent_provider_moves_at_once_and_is_held_out() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();

        let report = apply_at(&mut state, &mock, &cfg, &spent(), &[], NOW);
        assert_eq!(report.switched.len(), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        let notice = body_of(&mock, "post /api/session/ses_1/synthetic");
        assert!(
            notice.contains("window daily: 96.0% ≥ 95.0% (max_pct)"),
            "notice: {notice}"
        );
        assert_eq!(
            state.held.get("zai-coding-plan").map(|h| h.windows.clone()),
            Some(vec![HeldWindow {
                name: "daily".into(),
                resets_at_ms: Some(RESET),
            }])
        );

        // Still above resume_pct: held.
        let recovering = vec![
            snap("zai-coding-plan", &[("daily", 85.0)]),
            snap("zaleris", &[("daily", 20.0)]),
        ];
        apply_at(&mut state, &mock, &cfg, &recovering, &[], NOW + MIN);
        assert!(state.held.contains_key("zai-coding-plan"));

        // Under resume_pct: released, and a target again.
        let recovered = vec![
            snap("zai-coding-plan", &[("daily", 79.0)]),
            snap("zaleris", &[("daily", 20.0)]),
        ];
        apply_at(&mut state, &mock, &cfg, &recovered, &[], NOW + 2 * MIN);
        assert!(state.held.is_empty());
        assert_eq!(
            state.last.as_ref().and_then(|l| l.pick.as_deref()),
            Some(ZALERIS)
        );
    }

    #[test]
    fn a_new_cycle_releases_a_held_out_provider() {
        let cfg = config("");
        let mock = mock_with(&listing(&[]), ACTIVE, &[]);
        let mut state = State::default();
        apply_at(&mut state, &mock, &cfg, &spent(), &[], NOW);
        assert!(state.held.contains_key("zai-coding-plan"));

        // Still above resume_pct, but in a window that has rolled over:
        // the hold was against the old cycle.
        let mut rolled = spent();
        rolled[0].windows[0].used_pct = 90.0;
        rolled[0].windows[0].resets_at_ms = Some(RESET + 24 * 3_600_000);
        apply_at(&mut state, &mock, &cfg, &rolled, &[], NOW + MIN);
        assert!(state.held.is_empty());
    }

    // Burn priority --------------------------------------------------------

    const ZAI_BURN: &str = r#"
[arbiter.providers.zai-coding-plan.burn]
window = "daily"
hours = 1
used_max_pct = 90
"#;

    fn with_used(mut snaps: Vec<QuotaSnapshot>, provider: &str, pct: f64) -> Vec<QuotaSnapshot> {
        snaps
            .iter_mut()
            .find(|s| s.provider == provider)
            .unwrap()
            .windows[0]
            .used_pct = pct;
        snaps
    }

    #[test]
    fn burn_priority_takes_the_pick_and_the_defaults_with_it() {
        let cfg = config(ZAI_BURN);
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();
        // zaleris is first in the order; zai's window resets within the
        // hour with most of it left, so zai burns.
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(
            state.burn.get("zai-coding-plan"),
            Some(&BurnMark {
                window: "daily".into(),
                reset_at_ms: RESET,
                entered_at_ms: NOW,
            })
        );
        assert_eq!(
            state.last.as_ref().and_then(|l| l.pick.as_deref()),
            Some(ZAI_FLASH)
        );
        assert_eq!(report.patched.as_deref(), Some(ZAI_FLASH));
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 1);
        let patch = body_of(&mock, "patch /api/experimental/config");
        assert!(patch.contains(r#""model":"zai-coding-sleev/glm-5.3-flash""#));

        // Past the threshold — over max_pct, even — the burn holds: still
        // zai, and no second patch.
        apply_at(
            &mut state,
            &mock,
            &cfg,
            &with_used(healthy(), "zai-coding-plan", 96.0),
            &[],
            NOW + MIN,
        );
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 1);
        assert!(state.burn.contains_key("zai-coding-plan"));
        assert!(state.held.is_empty());
    }

    #[test]
    fn a_burn_mark_ends_with_its_window_and_a_new_cycle_can_burn_again() {
        let cfg = config(ZAI_BURN);
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert!(state.burn.contains_key("zai-coding-plan"));

        // A new cycle, a day off: nothing to burn any more.
        let next_reset = RESET + 24 * 3_600_000;
        let mut next = with_used(healthy(), "zai-coding-plan", 10.0);
        next[0].windows[0].resets_at_ms = Some(next_reset);
        apply_at(&mut state, &mock, &cfg, &next, &[], NOW + MIN);
        assert!(state.burn.is_empty());
        assert_eq!(
            state.last.as_ref().and_then(|l| l.pick.as_deref()),
            Some(ZALERIS)
        );

        // Half an hour before that reset: it burns again, against it.
        let later = next_reset - 30 * MIN;
        apply_at(&mut state, &mock, &cfg, &next, &[], later);
        assert_eq!(
            state.burn.get("zai-coding-plan").map(|m| m.reset_at_ms),
            Some(next_reset)
        );
        assert_eq!(
            state.last.as_ref().and_then(|l| l.pick.as_deref()),
            Some(ZAI_FLASH)
        );
    }

    #[test]
    fn a_burn_mark_ends_when_the_provider_is_marked_down_or_spent_hard() {
        let cfg = config(ZAI_BURN);
        let mock = mock_with(&listing(&[]), ACTIVE, &[]);
        let mut state = State::default();
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert!(state.burn.contains_key("zai-coding-plan"));

        // The breaker trips: out, burn or not.
        state.down.insert(
            "zai-coding-plan".into(),
            Down {
                at_ms: NOW,
                until_ms: NOW + 10 * MIN,
                reason: "429s".into(),
            },
        );
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + MIN);
        assert!(state.burn.is_empty());
        assert_eq!(
            state.last.as_ref().and_then(|l| l.pick.as_deref()),
            Some(ZALERIS)
        );

        // The mark expires while the window is still close: it burns again.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 11 * MIN);
        assert!(state.burn.contains_key("zai-coding-plan"));

        // Spent hard: done for this cycle.
        let mut gone = healthy();
        gone[0].exhausted = true;
        apply_at(&mut state, &mock, &cfg, &gone, &[], NOW + 12 * MIN);
        assert!(state.burn.is_empty());
    }

    #[test]
    fn a_stale_reading_neither_starts_nor_ends_a_burn() {
        let cfg = config(ZAI_BURN);
        let mock = mock_with(&listing(&[]), ACTIVE, &[]);
        let mut state = State::default();
        let mut stale = healthy();
        stale[0].stale = true;
        apply_at(&mut state, &mock, &cfg, &stale, &[], NOW);
        assert!(state.burn.is_empty());

        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert!(state.burn.contains_key("zai-coding-plan"));
        // Stale readings in between do not end it…
        apply_at(&mut state, &mock, &cfg, &stale, &[], NOW + MIN);
        assert!(state.burn.contains_key("zai-coding-plan"));
        // …but the reset passing does, reading or no reading.
        apply_at(&mut state, &mock, &cfg, &stale, &[], RESET + MIN);
        assert!(state.burn.is_empty());
    }

    #[test]
    fn removing_the_burn_rule_drops_its_mark() {
        let mock = mock_with(&listing(&[]), ACTIVE, &[]);
        let mut state = State::default();
        apply_at(&mut state, &mock, &config(ZAI_BURN), &healthy(), &[], NOW);
        assert!(state.burn.contains_key("zai-coding-plan"));
        apply_at(&mut state, &mock, &config(""), &healthy(), &[], NOW + MIN);
        assert!(state.burn.is_empty());
    }

    #[test]
    fn an_expired_down_mark_neither_ends_nor_blocks_a_burn() {
        // `arbiter switch` evaluates without sweeping expired marks first.
        let cfg = config(ZAI_BURN);
        let at = |now| Clock::at(&cfg.arbiter, now).unwrap();
        let mut state = State::default();
        state.down.insert(
            "zai-coding-plan".into(),
            Down {
                at_ms: NOW - 11 * MIN,
                until_ms: NOW - MIN,
                reason: "429s".into(),
            },
        );
        update_burn(&mut state, &cfg.arbiter, &healthy(), &at(NOW));
        assert!(state.burn.contains_key("zai-coding-plan"));
        update_burn(&mut state, &cfg.arbiter, &healthy(), &at(NOW + MIN));
        assert!(state.burn.contains_key("zai-coding-plan"));
    }

    #[test]
    fn a_failed_reading_does_not_start_a_burn() {
        let cfg = config(ZAI_BURN);
        let mut failed = healthy();
        failed[0].error = Some("502 Bad Gateway".into());
        let mut state = State::default();
        update_burn(
            &mut state,
            &cfg.arbiter,
            &failed,
            &Clock::at(&cfg.arbiter, NOW).unwrap(),
        );
        assert!(state.burn.is_empty());
    }

    #[test]
    fn a_switched_off_provider_does_not_burn() {
        let mut cfg = config(ZAI_BURN);
        cfg.arbiter
            .providers
            .get_mut("zai-coding-plan")
            .unwrap()
            .enabled = Some(false);
        let mut state = State::default();
        update_burn(
            &mut state,
            &cfg.arbiter,
            &healthy(),
            &Clock::at(&cfg.arbiter, NOW).unwrap(),
        );
        assert!(state.burn.is_empty());
    }

    #[test]
    fn a_mark_for_a_provider_that_left_the_config_is_dropped() {
        let cfg = config(ZAI_BURN);
        let mut state = State::default();
        state.burn.insert(
            "gone".into(),
            BurnMark {
                window: "daily".into(),
                reset_at_ms: RESET,
                entered_at_ms: NOW,
            },
        );
        update_burn(
            &mut state,
            &cfg.arbiter,
            &healthy(),
            &Clock::at(&cfg.arbiter, NOW).unwrap(),
        );
        assert!(!state.burn.contains_key("gone"));
    }

    #[test]
    fn a_manual_change_is_respected_for_the_cooldown() {
        let cfg = config("");
        let mut state = State::default();
        state.sessions.insert(
            "ses_1".into(),
            SessionState {
                seen: Some(ZAI_FLASH.into()),
                seen_since_ms: NOW - 10 * MIN,
                ..Default::default()
            },
        );
        // The user moved the session to RouterPlus by hand.
        let mock = mock_with(
            &listing(&[on("routerplus", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[],
        );
        let mut snapshots = healthy();
        snapshots.push(snap("routerplus", &[("pass", 10.0)]));
        apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW);
        let entry = &state.sessions["ses_1"];
        assert_eq!(entry.manual_until_ms, Some(NOW + 1_800_000));
        assert_eq!(entry.applied, None);

        // Within the cooldown nothing moves it, min stay long since served.
        apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW + 29 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 0);

        // After it, the arbiter may take over again.
        apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW + 31 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        assert_eq!(state.sessions["ses_1"].applied.as_deref(), Some(ZALERIS));
    }

    #[test]
    fn a_guard_route_is_not_a_manual_change() {
        let cfg = config("");
        let mut state = State::default();
        state.sessions.insert(
            "ses_1".into(),
            SessionState {
                seen: Some(ZAI_FLASH.into()),
                seen_since_ms: NOW - 10 * MIN,
                ..Default::default()
            },
        );
        let mock = mock_with(
            &listing(&[on("routerplus", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[],
        );
        let routed = [(
            "ses_1".to_owned(),
            "zai-coding-plan".to_owned(),
            "routerplus/deepseek-v4.1-flash-1214".to_owned(),
        )];
        apply_at(&mut state, &mock, &cfg, &spent(), &routed, NOW);
        let entry = &state.sessions["ses_1"];
        assert_eq!(entry.manual_until_ms, None);
        assert_eq!(
            entry.applied.as_deref(),
            Some("routerplus/deepseek-v4.1-flash-1214")
        );
    }

    #[test]
    fn a_flagship_session_stays_until_its_provider_is_spent() {
        let cfg = config("");
        let mock = mock_with(&listing(&[on("zai-coding-sleev", "glm-5.4")]), ACTIVE, &[]);
        let mut state = State::default();
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 60 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 0);

        apply_at(&mut state, &mock, &cfg, &spent(), &[], NOW + 61 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
    }

    #[test]
    fn subagents_and_idle_sessions_are_left_alone() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[
                session_row("ses_1", "zai-coding-sleev", "glm-5.3-flash", Some("ses_0")),
                session_row("ses_2", "zai-coding-sleev", "glm-5.3-flash", None),
            ]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();
        let report = apply_at(&mut state, &mock, &cfg, &spent(), &[], NOW);
        assert!(report.switched.is_empty());
        assert_eq!(hits(&mock, "post /api/session"), 0);
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn an_unknown_reading_keeps_sessions_where_they_are() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();
        let mut stale = healthy();
        stale[0].fetched_at_ms = Some(NOW - 3_600_000);
        stale[0].stale = true;

        let report = apply_at(&mut state, &mock, &cfg, &stale, &[], NOW);
        apply_at(&mut state, &mock, &cfg, &stale, &[], NOW + 20 * MIN);
        assert!(report.switched.is_empty());
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 0);
    }

    #[test]
    fn a_session_without_a_credential_moves_at_once() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();
        let mut snapshots = healthy();
        snapshots[0].fetched_at_ms = Some(NOW - 60_000);
        snapshots[0].stale = false;
        snapshots[0].error = Some("no credential for provider zai-coding-plan".into());

        let report = apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW);
        assert_eq!(report.switched.len(), 1);
        assert!(
            body_of(&mock, "post /api/session/ses_1/synthetic")
                .contains("no credential for provider zai-coding-plan")
        );
    }

    #[test]
    fn a_failed_switch_backs_off() {
        let cfg = config("");
        let mut state = State::default();
        state.sessions.insert(
            "ses_1".into(),
            SessionState {
                seen: Some(ZAI_FLASH.into()),
                seen_since_ms: NOW - 60 * MIN,
                ..Default::default()
            },
        );
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[(
                "POST /api/session/ses_1/model",
                "500 Internal Server Error",
                "{}",
            )],
        );
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        assert!(state.sessions["ses_1"].error.is_some());
        // The daemon ticks every 20 s; a refusal stands for a while.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 20_000);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 6 * MIN);
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 2);
    }

    #[test]
    fn a_switch_notice_honours_the_template() {
        let cfg = config(
            r#"
[quota.format]
switch = "{from} → {to}: {reason} ({schedule})"
"#,
        );
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        let mut state = State::default();
        state.sessions.insert(
            "ses_1".into(),
            SessionState {
                seen: Some(ZAI_FLASH.into()),
                seen_since_ms: NOW - 60 * MIN,
                ..Default::default()
            },
        );
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        let notice = body_of(&mock, "post /api/session/ses_1/synthetic");
        assert!(
            notice.contains(&format!(
                "{ZAI_FLASH} → {ZALERIS}: the all schedule favours {ZALERIS} (all)"
            )),
            "notice: {notice}"
        );
    }

    #[test]
    fn sessions_gone_from_the_listing_are_forgotten() {
        let cfg = config("");
        let mut state = State::default();
        state
            .sessions
            .insert("ses_gone".into(), SessionState::default());
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(state.sessions.keys().collect::<Vec<_>>(), ["ses_1"]);
    }

    // -- new sessions -------------------------------------------------------

    #[test]
    fn agent_defaults_follow_the_pick() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();

        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(report.patched.as_deref(), Some(ZALERIS));
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 1);
        let patch = body_of(&mock, "patch /api/experimental/config");
        assert!(patch.contains(r#""agents""#), "patch: {patch}");
        assert!(patch.contains(r#""build""#) && patch.contains(r#""plan""#));
        assert!(patch.contains(r#""model":"zaleris/deepseek-v4.1-flash-1214""#));
        assert_eq!(
            state.patched.as_ref().map(|p| p.pick.as_str()),
            Some(ZALERIS)
        );

        // The pick did not change: no second patch.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + MIN);
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 1);
    }

    #[test]
    fn a_failed_patch_backs_off() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[(
                "PATCH /api/experimental/config",
                "500 Internal Server Error",
                "{}",
            )],
        );
        let mut state = State::default();
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(report.patched, None);
        assert!(state.patch_error.is_some());
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + MIN);
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 1);
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 6 * MIN);
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 2);
    }

    #[test]
    fn no_agents_configured_means_no_patch() {
        let cfg = config("agents = []");
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(report.patched, None);
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 0);
    }

    #[test]
    fn a_schedule_change_repatches_the_defaults() {
        // 23:00–24:00 on weekdays, listed first: the first match wins over
        // the all-day entry.
        let cfg = config(
            r#"
[[arbiter.schedule]]
name = "night"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "23:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris"]
"#,
        );
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();
        // 23:00 WIB on a Friday: the night entry wins (first match).
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(report.patched.as_deref(), Some(ZAI_FLASH));
        // 22:00 WIB: only the all-day entry covers it.
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW - 3_600_000);
        assert_eq!(report.patched.as_deref(), Some(ZALERIS));
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 2);
    }

    // -- state and log ------------------------------------------------------

    #[test]
    fn a_switch_is_logged_with_the_local_time() {
        let dir = scratch("log");
        let log = dir.join("arbiter.log");
        fs::create_dir_all(&dir).unwrap();
        log_action_at(
            &log,
            "2027-01-01 23:11",
            "switch",
            "ses_1",
            "a → b\t(the all schedule)",
        )
        .unwrap();
        log_action_at(
            &log,
            "2027-01-01 23:12",
            "held",
            "zai-coding-plan",
            "daily: 96% ≥ 95",
        )
        .unwrap();
        assert_eq!(
            read_log_from(&log, 5),
            [
                (
                    "2027-01-01 23:11".to_owned(),
                    "switch".to_owned(),
                    "ses_1".to_owned(),
                    "a → b (the all schedule)".to_owned()
                ),
                (
                    "2027-01-01 23:12".to_owned(),
                    "held".to_owned(),
                    "zai-coding-plan".to_owned(),
                    "daily: 96% ≥ 95".to_owned()
                ),
            ]
        );
        assert_eq!(read_log_from(&log, 1).len(), 1);
        assert_eq!(read_log_from(&log, 1)[0].1, "held");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_log_rotates_at_half_a_megabyte() {
        let dir = scratch("rotate");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("arbiter.log");
        fs::write(&log, "x".repeat(LOG_MAX_BYTES as usize)).unwrap();
        log_action_at(&log, "2027-01-01 23:11", "switch", "ses_1", "a → b").unwrap();
        assert!(dir.join("arbiter.log.1").exists());
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "2027-01-01 23:11\tswitch\tses_1\ta → b\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_round_trips_through_a_file() {
        let dir = scratch("state");
        let path = dir.join("nested/arbiter.json");
        // Missing file: a fresh start.
        assert_eq!(State::load_from(&path).unwrap(), State::default());

        let mut state = State::default();
        state.sessions.insert(
            "ses_1".into(),
            SessionState {
                seen: Some(ZAI_FLASH.into()),
                seen_since_ms: NOW,
                applied: Some(ZALERIS.into()),
                applied_at_ms: Some(NOW),
                manual_until_ms: Some(NOW + 1_800_000),
                error: Some(SwitchError {
                    at_ms: NOW,
                    error: "boom".into(),
                }),
                preferred: BTreeMap::from([("zai-coding-plan".into(), "glm-5.3-flash".into())]),
            },
        );
        state.held.insert(
            "zai-coding-plan".into(),
            Held {
                since_ms: NOW,
                windows: vec![HeldWindow {
                    name: "daily".into(),
                    resets_at_ms: Some(RESET),
                }],
            },
        );
        state.patched = Some(Patched {
            pick: ZALERIS.into(),
            models: BTreeMap::from([
                ("build".into(), ZALERIS.into()),
                ("plan".into(), ZALERIS.into()),
            ]),
            at_ms: NOW,
        });
        state.last = Some(Last {
            at_ms: NOW,
            schedule: Some("all".into()),
            pick: Some(ZALERIS.into()),
        });
        state.burn.insert(
            "zai-coding-plan".into(),
            BurnMark {
                window: "daily".into(),
                reset_at_ms: RESET,
                entered_at_ms: NOW,
            },
        );
        state.save_to(&path).unwrap();

        let mut back = State::load_from(&path).unwrap();
        back.schema = 0;
        assert_eq!(back, state);

        // A newer mdrv-oc wrote it: not ours to interpret.
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("\"schema\": 2", "\"schema\": 99");
        fs::write(&path, text).unwrap();
        assert_eq!(State::load_from(&path).unwrap(), State::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_forgets_and_restores() {
        let dir = scratch("reset");
        let path = dir.join("arbiter.json");
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();
        state
            .sessions
            .insert("ses_1".into(), SessionState::default());
        state
            .sessions
            .insert("ses_2".into(), SessionState::default());
        state.patched = Some(Patched {
            pick: ZALERIS.into(),
            models: BTreeMap::new(),
            at_ms: NOW,
        });
        // What the global config said before the arbiter came: build on the
        // flagship, plan with a model of its own.
        state
            .restore
            .insert("build".into(), Some("zai-coding-sleev/glm-5.4".into()));
        state.restore.insert("plan".into(), None);
        state.save_to(&path).unwrap();

        // One session only: the rest stays, OpenCode is not touched.
        let report = reset_at(&path, Some(&ep(&mock)), Some("ses_1"), false).unwrap();
        assert_eq!(
            report,
            ResetReport {
                sessions_cleared: 1,
                restored: false,
                put_back: BTreeMap::new()
            }
        );
        let back = State::load_from(&path).unwrap();
        assert_eq!(back.sessions.keys().collect::<Vec<_>>(), ["ses_2"]);
        assert!(back.patched.is_some());
        assert_eq!(back.restore.len(), 2);
        assert_eq!(hits(&mock, "patch"), 0);

        // A plain reset forgets the sessions but keeps what it replaced —
        // that record is the only copy of it.
        let report = reset_at(&path, None, None, false).unwrap();
        assert_eq!(report.sessions_cleared, 1);
        let back = State::load_from(&path).unwrap();
        assert!(back.sessions.is_empty() && back.patched.is_none());
        assert_eq!(back.restore.len(), 2);
        assert_eq!(hits(&mock, "patch"), 0);

        // Everything, and the agents' defaults back to what they were.
        let report = reset_at(&path, Some(&ep(&mock)), None, true).unwrap();
        assert_eq!(
            report,
            ResetReport {
                sessions_cleared: 0,
                restored: true,
                put_back: BTreeMap::from([
                    (
                        "build".to_owned(),
                        Some("zai-coding-sleev/glm-5.4".to_owned())
                    ),
                    ("plan".to_owned(), None),
                ])
            }
        );
        let back = State::load_from(&path).unwrap();
        assert!(
            back.sessions.is_empty()
                && back.patched.is_none()
                && back.last.is_none()
                && back.restore.is_empty()
        );
        let patch = body_of(&mock, "patch /api/experimental/config");
        assert!(
            patch.contains(r#""model":"zai-coding-sleev/glm-5.4""#),
            "patch: {patch}"
        );
        assert!(patch.contains(r#""model":null"#), "patch: {patch}");
        assert_eq!(hits(&mock, "patch"), 1);

        // Nothing replaced, nothing to restore: OpenCode is not asked.
        let report = reset_at(&path, Some(&ep(&mock)), None, true).unwrap();
        assert!(!report.restored);
        assert_eq!(hits(&mock, "patch"), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_defaults_the_arbiter_replaced_are_remembered_for_a_restore() {
        let file = serde_json::json!({
            "model": "zai-coding-sleev/glm-5.4",
            "agents": {
                "build": { "model": "zai-coding-sleev/glm-5.4", "mode": "primary" },
                "plan": { "mode": "primary" },
                "explore": { "model": "openkodo/other" }
            }
        });
        let _disk = on_disk(Some(file));
        let cfg = config(r#"agents = ["build", "plan", "general"]"#);
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();

        // The pick is Zaleris: build's flagship is replaced (and remembered),
        // plan had no model of its own (remembered as none), and `general`
        // was not in the file at all.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(
            state.restore,
            BTreeMap::from([
                (
                    "build".to_owned(),
                    Some("zai-coding-sleev/glm-5.4".to_owned())
                ),
                ("plan".to_owned(), None),
                ("general".to_owned(), None),
            ])
        );

        // Known agents are not asked about again, whichever way they go:
        // a later patch remembers nothing new.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + MIN);
        assert_eq!(state.restore.len(), 3);
    }

    #[test]
    fn an_agent_on_the_picks_provider_keeps_its_own_model() {
        // The user runs build on the flagship: not the arbiter's to change.
        let file = serde_json::json!({
            "agents": {
                "build": { "model": "zai-coding-sleev/glm-5.4" },
                "plan": { "model": "zai-coding-sleev/glm-5.3-flash" }
            }
        });
        let _disk = on_disk(Some(file));
        // 23:00 on a Friday: the night entry puts Z.AI first.
        let cfg = config(
            r#"
[[arbiter.schedule]]
name = "night"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "23:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris"]
"#,
        );
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();

        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(report.patched, None);
        assert_eq!(hits(&mock, "patch /api/experimental/config"), 0);
        let patched = state.patched.as_ref().expect("reconciled");
        assert_eq!(patched.pick, ZAI_FLASH);
        assert_eq!(
            patched.models,
            BTreeMap::from([
                ("build".to_owned(), "zai-coding-sleev/glm-5.4".to_owned()),
                ("plan".to_owned(), ZAI_FLASH.to_owned()),
            ])
        );
        assert!(state.restore.is_empty());

        // The pick moves to Zaleris (the all-day entry, an hour earlier):
        // both agents are asked to move, and what they had is remembered —
        // build's flagship, plan's flash.
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW - 3_600_000);
        assert_eq!(report.patched.as_deref(), Some(ZALERIS));
        let patch = body_of(&mock, "patch /api/experimental/config");
        assert!(patch.contains(r#""build""#), "patch: {patch}");
        assert!(patch.contains(r#""plan""#), "patch: {patch}");
        assert_eq!(
            state.restore,
            BTreeMap::from([
                (
                    "build".to_owned(),
                    Some("zai-coding-sleev/glm-5.4".to_owned())
                ),
                ("plan".to_owned(), Some(ZAI_FLASH.to_owned())),
            ])
        );
    }

    #[test]
    fn returning_to_a_provider_gives_an_agent_its_own_model_back() {
        let cfg = config("");
        let mock = mock_with(
            &listing(&[]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "204 No Content", "")],
        );
        let mut state = State::default();

        // The user's build runs the flagship; the arbiter moves it to
        // Zaleris (the all-day pick) and remembers.
        let _disk = on_disk(Some(serde_json::json!({
            "agents": { "build": { "model": "zai-coding-sleev/glm-5.4" } }
        })));
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW);
        assert_eq!(
            state.restore.get("build").and_then(Option::as_deref),
            Some("zai-coding-sleev/glm-5.4")
        );

        // OpenCode now has what the arbiter wrote. The night entry makes
        // Z.AI the pick: build goes back to the flagship, not to flash.
        let _disk = on_disk(Some(serde_json::json!({
            "agents": { "build": { "model": ZALERIS } }
        })));
        let cfg = config(
            r#"
[[arbiter.schedule]]
name = "night"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "23:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris"]
"#,
        );
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + MIN);
        assert_eq!(report.patched.as_deref(), Some(ZAI_FLASH));
        let patch = last_body_of(&mock, "patch /api/experimental/config");
        assert!(
            patch.contains(r#""model":"zai-coding-sleev/glm-5.4""#),
            "patch: {patch}"
        );
        // What is remembered is still the original choice.
        assert_eq!(
            state.restore.get("build").and_then(Option::as_deref),
            Some("zai-coding-sleev/glm-5.4")
        );
    }

    #[test]
    fn a_session_goes_back_to_the_model_the_user_chose_there() {
        // First seen on the flagship while Z.AI is spent: moved off, and the
        // flagship is remembered as the user's choice on Z.AI.
        let cfg = config("");
        let mut state = State::default();
        let mock = mock_with(&listing(&[on("zai-coding-sleev", "glm-5.4")]), ACTIVE, &[]);
        let report = apply_at(&mut state, &mock, &cfg, &spent(), &[], NOW);
        assert_eq!(
            report.switched,
            [(
                "ses_1".to_owned(),
                "zai-coding-sleev/glm-5.4".to_owned(),
                ZALERIS.to_owned()
            )]
        );
        assert_eq!(
            state.sessions["ses_1"]
                .preferred
                .get("zai-coding-plan")
                .map(String::as_str),
            Some("glm-5.4")
        );

        // Z.AI recovered and the night entry makes it the pick: the session
        // goes back to the flagship — the user's choice, not a pick; the
        // arbiter would have asked for flash.
        let cfg = config(
            r#"
[[arbiter.schedule]]
name = "night"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "23:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris"]
"#,
        );
        let mock = mock_with(
            &listing(&[on("zaleris", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[],
        );
        // The observation of the landed switch restarts the stay timer, so
        // the move back waits for `min_stay_secs` too.
        apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 25 * MIN);
        let report = apply_at(&mut state, &mock, &cfg, &healthy(), &[], NOW + 40 * MIN);
        assert_eq!(
            report.switched,
            [(
                "ses_1".to_owned(),
                ZALERIS.to_owned(),
                "zai-coding-sleev/glm-5.4".to_owned()
            )]
        );
        let switch = last_body_of(&mock, "post /api/session/ses_1/model");
        assert!(
            switch.contains(r#""id":"glm-5.4""#)
                && switch.contains(r#""providerid":"zai-coding-sleev""#),
            "switch: {switch}"
        );
    }

    #[test]
    fn reset_without_a_server_still_forgets() {
        let dir = scratch("reset-noserver");
        let path = dir.join("arbiter.json");
        let mut state = State::default();
        state.held.insert(
            "zai-coding-plan".into(),
            Held {
                since_ms: NOW,
                windows: Vec::new(),
            },
        );
        state.save_to(&path).unwrap();
        let report = reset_at(&path, None, None, false).unwrap();
        assert_eq!(report.sessions_cleared, 0);
        assert!(State::load_from(&path).unwrap().held.is_empty());
        // Nothing was replaced, so there is nothing a server is needed for.
        assert!(!reset_at(&path, None, None, true).unwrap().restored);
        // Restoring what was replaced needs a server to talk to.
        let mut state = State::load_from(&path).unwrap();
        state.restore.insert("build".into(), None);
        state.save_to(&path).unwrap();
        assert!(reset_at(&path, None, None, true).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_clock_stamps_in_the_configured_zone() {
        let clock = Clock::at(&config("").arbiter, NOW).unwrap();
        assert_eq!(clock.minute, 23 * 60);
        assert_eq!(clock.weekday, Weekday::Fri);
        assert_eq!(
            clock.stamp(NOW + 11 * MIN).as_deref(),
            Some("2027-01-01 23:11")
        );
        assert_eq!(
            clock.stamp(NOW + 3_600_000).as_deref(),
            Some("2027-01-02 00:00")
        );
    }

    #[test]
    fn two_recent_failures_trip_the_breaker() {
        let cfg = config("");
        let dir = scratch("breaker");
        fs::create_dir_all(&dir).unwrap();
        let inbox = dir.join("arbiter-failures.jsonl");
        let clock = Clock::manual(NOW, 0, Weekday::Mon);
        let mut state = State::default();
        std::fs::write(
            &inbox,
            format!(
                "{{\"provider\":\"zaleris\",\"at_ms\":{},\"error\":\"Our provider has reached \
                 its limit.\"}}\n{{\"provider\":\"zaleris\",\"at_ms\":{},\"error\":\"Our provider \
                 has reached its limit.\"}}\n",
                NOW - 2 * MIN,
                NOW - MIN
            ),
        )
        .unwrap();
        drain_failures_from(&inbox, &mut state, &cfg, &clock, NOW).unwrap();
        let down = state.down.get("zaleris").unwrap();
        assert_eq!(down.until_ms, NOW + DOWN_MS);
        assert!(
            down.reason.contains("2 failures") && down.reason.contains("reached its limit"),
            "{}",
            down.reason
        );
        // Counted once: the file is drained.
        assert_eq!(std::fs::read_to_string(&inbox).unwrap(), "");

        // An old failure is outside the window; one alone trips nothing.
        std::fs::write(
            &inbox,
            format!(
                "{{\"provider\":\"openkodo\",\"at_ms\":{}}}\n",
                NOW - 20 * MIN
            ),
        )
        .unwrap();
        drain_failures_from(&inbox, &mut state, &cfg, &clock, NOW).unwrap();
        assert!(!state.down.contains_key("openkodo"));

        // A provider the arbiter does not know is ignored outright.
        std::fs::write(&inbox, "{\"provider\":\"nope\"}\n").unwrap();
        drain_failures_from(&inbox, &mut state, &cfg, &clock, NOW).unwrap();
        assert!(!state.down.contains_key("nope"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_mark_moves_sessions_off_and_an_expired_one_is_forgotten() {
        let cfg = config("");
        let snapshots = healthy();

        // Expired: pruned in the pass, and the session on it is the pick, so
        // nothing moves.
        let mut state = State::default();
        state.down.insert(
            "zaleris".into(),
            Down {
                at_ms: NOW - 600_000,
                until_ms: NOW - 1_000,
                reason: "api down".into(),
            },
        );
        let mock = mock_with(
            &listing(&[on("zaleris", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "200 OK", "{}")],
        );
        apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW);
        assert!(state.down.is_empty());
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 0);

        // Live mark: the provider is out, so the pick falls through and the
        // session on it is moved off — hard, because it is unusable.
        let mut state = State::default();
        state.down.insert(
            "zaleris".into(),
            Down {
                at_ms: NOW - 60_000,
                until_ms: NOW + 600_000,
                reason: "upstream limit".into(),
            },
        );
        let mock = mock_with(
            &listing(&[on("zaleris", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[("PATCH /api/experimental/config", "200 OK", "{}")],
        );
        let report = apply_at(&mut state, &mock, &cfg, &snapshots, &[], NOW);
        assert_eq!(
            report.switched,
            vec![(
                "ses_1".to_owned(),
                "zaleris/deepseek-v4.1-flash-1214".to_owned(),
                ZAI_FLASH.to_owned(),
            )]
        );
        let notice = last_body_of(&mock, "post /api/session/ses_1/synthetic");
        assert!(notice.contains("marked down"), "{notice}");
    }

    #[test]
    fn probes_run_one_per_interval_and_a_success_clears_the_mark() {
        let cfg = config("probe_interval_secs = 300");
        let dir = scratch("probe-clear");
        let path = dir.join("arbiter.json");
        mark_down_at(
            &path,
            &cfg.arbiter,
            "zaleris",
            None,
            false,
            Some("upstream limit".into()),
            false,
        )
        .unwrap();
        let mut state = State::load_from(&path).unwrap();
        let clock = Clock::manual(NOW, 10 * 60, Weekday::Fri);

        // A failing probe keeps the mark and is remembered.
        let mut sent: Vec<String> = Vec::new();
        probe_tick(&mut state, &cfg, &clock, &mut |_, id| {
            sent.push(id.to_owned());
            probe::Outcome::fail("429")
        });
        assert_eq!(sent, ["zaleris"]);
        assert!(state.down.contains_key("zaleris"));
        assert_eq!(state.probe["zaleris"].detail, "429");

        // Inside the interval nothing new is sent.
        probe_tick(&mut state, &cfg, &clock, &mut |_, _| {
            sent.push("again".into());
            probe::Outcome::fail("429")
        });
        assert_eq!(sent.len(), 1);

        // A success clears the mark, and the next tick has nothing to probe.
        let later = Clock::manual(NOW + 5 * MIN, 15 * 60, Weekday::Fri);
        probe_tick(&mut state, &cfg, &later, &mut |_, _| probe::Outcome {
            ok: true,
            detail: "200".into(),
        });
        assert!(!state.down.contains_key("zaleris"));
        assert!(state.probe["zaleris"].ok);
        probe_tick(&mut state, &cfg, &later, &mut |_, _| {
            sent.push("after".into());
            probe::Outcome::fail("429")
        });
        assert_eq!(sent.len(), 1);

        // The record survives a save/load.
        state.save_to(&path).unwrap();
        let back = State::load_from(&path).unwrap();
        assert!(!back.down.contains_key("zaleris"));
        assert!(back.probe["zaleris"].ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probing_is_off_without_an_interval() {
        let cfg = config("");
        let mut state = State::default();
        state.down.insert(
            "zaleris".to_owned(),
            Down {
                at_ms: NOW,
                until_ms: NOW + 10 * MIN,
                reason: "x".into(),
            },
        );
        probe_tick(
            &mut state,
            &cfg,
            &Clock::manual(NOW, 0, Weekday::Fri),
            &mut |_, _| {
                panic!("no request without an interval");
            },
        );
    }

    #[test]
    fn a_probe_can_be_switched_off_per_provider() {
        let cfg = config(
            "probe_interval_secs = 300\n\n[arbiter.providers.zaleris.probe]\nenabled = false\n",
        );
        let mut state = State::default();
        state.down.insert(
            "zaleris".to_owned(),
            Down {
                at_ms: NOW,
                until_ms: NOW + 10 * MIN,
                reason: "x".into(),
            },
        );
        probe_tick(
            &mut state,
            &cfg,
            &Clock::manual(NOW, 0, Weekday::Fri),
            &mut |_, _| {
                panic!("this provider opted out");
            },
        );
        assert!(state.down.contains_key("zaleris"));
        assert!(state.probe.is_empty());
    }

    #[test]
    fn a_probe_hold_waits_for_a_probe_not_the_clock() {
        let cfg = config("");
        let dir = scratch("probe-hold");
        let path = dir.join("arbiter.json");
        let report = mark_down_at(
            &path,
            &cfg.arbiter,
            "zaleris",
            None,
            true,
            Some("still broken".into()),
            false,
        )
        .unwrap();
        assert_eq!(report.until_ms, Some(i64::MAX));
        let state = State::load_from(&path).unwrap();
        assert_eq!(state.down["zaleris"].until_ms, i64::MAX);

        // Out at any clock, in words rather than a stamp.
        let clock = Clock::manual(NOW + 90 * MIN, 11 * 60 + 30, Weekday::Fri);
        let d = evaluate_with(
            &cfg.arbiter,
            &clock,
            &healthy(),
            &BTreeMap::new(),
            &state.down,
            &BTreeMap::new(),
        );
        let zaleris = d.candidate("zaleris").unwrap();
        assert_eq!(zaleris.health, Health::Spent);
        assert!(
            zaleris
                .reasons
                .iter()
                .any(|r| r.contains("marked down until a probe passes")),
            "{:?}",
            zaleris.reasons
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_down_takes_a_provider_out_and_clear_brings_it_back() {
        let cfg = config("");
        let dir = scratch("mark-down");
        let path = dir.join("arbiter.json");
        let before = now_ms();
        let report = mark_down_at(
            &path,
            &cfg.arbiter,
            "zaleris",
            Some(15),
            false,
            Some("upstream limit".into()),
            false,
        )
        .unwrap();
        assert!(report.down);
        assert!(report.until_ms.unwrap() >= before + 15 * 60_000);
        assert_eq!(
            State::load_from(&path).unwrap().down["zaleris"].reason,
            "upstream limit"
        );

        // An unknown provider is refused.
        assert!(mark_down_at(&path, &cfg.arbiter, "nope", None, false, None, false).is_err());

        // Clearing removes the mark; clearing again finds nothing.
        let report = mark_down_at(&path, &cfg.arbiter, "zaleris", None, false, None, true).unwrap();
        assert!(!report.down && report.cleared);
        assert!(State::load_from(&path).unwrap().down.is_empty());
        assert!(
            !mark_down_at(&path, &cfg.arbiter, "zaleris", None, false, None, true)
                .unwrap()
                .cleared
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_moves_a_session_and_is_idempotent() {
        let dir = scratch("switch-move");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("arbiter.json");
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );

        let report = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some(ZALERIS),
            Some("ses_1"),
            None,
            NOW,
            &[],
        )
        .unwrap();
        assert!(report.moved);
        assert_eq!(report.session, "ses_1");
        assert_eq!(report.from, ZAI_FLASH);
        assert_eq!(report.to, ZALERIS);
        let state = State::load_from(&path).unwrap();
        assert_eq!(state.sessions["ses_1"].applied.as_deref(), Some(ZALERIS));
        let switch = last_body_of(&mock, "post /api/session/ses_1/model");
        assert!(
            switch.contains(r#""providerid":"zaleris""#) && switch.contains("deepseek"),
            "switch: {switch}"
        );

        // Already on the target: a no-op, no second switch. The listing has
        // to reflect the move — the mock keeps answering the first one.
        let moved_mock = mock_with(
            &listing(&[on("zaleris", "deepseek-v4.1-flash-1214")]),
            ACTIVE,
            &[],
        );
        let again = switch_to_ep(
            &ep(&moved_mock),
            &path,
            &cfg,
            Some(ZALERIS),
            Some("ses_1"),
            None,
            NOW,
            &[],
        )
        .unwrap();
        assert!(!again.moved && again.detail == "already there");
        assert_eq!(hits(&moved_mock, "post /api/session/ses_1/model"), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_explicit_switch_checks_the_allowlist_and_the_spelling() {
        let dir = scratch("switch-check");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("arbiter.json");
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );

        let flagship = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some("zai-coding-sleev/glm-5.4"),
            Some("ses_1"),
            None,
            NOW,
            &[],
        );
        assert!(flagship.unwrap_err().to_string().contains("flagship"));

        let unknown = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some("nope/model"),
            Some("ses_1"),
            None,
            NOW,
            &[],
        );
        assert!(unknown.unwrap_err().to_string().contains("allowlist"));

        let malformed = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some("just-a-model"),
            Some("ses_1"),
            None,
            NOW,
            &[],
        );
        assert!(
            malformed
                .unwrap_err()
                .to_string()
                .contains("PROVIDER/MODEL")
        );

        let unmatched = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some(ZALERIS),
            Some("ses_none"),
            None,
            NOW,
            &[],
        );
        assert!(
            unmatched
                .unwrap_err()
                .to_string()
                .contains("no session matches")
        );

        // A subagent is never moved.
        let rows = session_row("ses_1", "zai-coding-sleev", "glm-5.3-flash", Some("ses_0"));
        let mock = mock_with(&listing(&[rows]), ACTIVE, &[]);
        let sub = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            Some(ZALERIS),
            Some("ses_1"),
            None,
            NOW,
            &[],
        );
        assert!(sub.unwrap_err().to_string().contains("subagent"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_auto_follows_the_pick_and_the_breaker() {
        let dir = scratch("switch-auto");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("arbiter.json");
        let cfg = config("");
        let mock = mock_with(
            &listing(&[on("zai-coding-sleev", "glm-5.3-flash")]),
            ACTIVE,
            &[],
        );

        // Two failures reported under the OpenCode id alias: they trip the
        // quota id `zai-coding-plan`.
        fs::write(
            path.with_file_name("arbiter-failures.jsonl"),
            format!(
                "{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{},\"error\":\"reached its limit\"}}\n{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{},\"error\":\"reached its limit\"}}\n",
                NOW - MIN,
                NOW - 2 * MIN
            ),
        )
        .unwrap();

        // Auto picks past the marked-down Z.AI (which the session is on)
        // onto zaleris, spelled as OpenCode's provider id.
        let report = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            None,
            Some("ses_1"),
            None,
            NOW,
            &healthy(),
        )
        .unwrap();
        assert!(report.moved);
        assert_eq!(report.to, ZALERIS);
        let state = State::load_from(&path).unwrap();
        assert!(state.down.contains_key("zai-coding-plan"));
        let switch = last_body_of(&mock, "post /api/session/ses_1/model");
        assert!(
            switch.contains(r#""providerid":"zaleris""#) && switch.contains("deepseek"),
            "switch: {switch}"
        );

        // No pick left: refused with a pointer at `explain`. Z.AI stays
        // down; now zaleris fails too, under its own (unaliased) id.
        fs::write(
            path.with_file_name("arbiter-failures.jsonl"),
            format!(
                "{{\"provider\":\"zaleris\",\"at_ms\":{}}}\n{{\"provider\":\"zaleris\",\"at_ms\":{}}}\n{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{}}}\n{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{}}}\n",
                NOW, NOW, NOW, NOW
            ),
        )
        .unwrap();
        let nothing = switch_to_ep(
            &ep(&mock),
            &path,
            &cfg,
            None,
            Some("ses_1"),
            None,
            NOW + 4 * 60_000,
            &healthy(),
        );
        assert!(
            nothing
                .unwrap_err()
                .to_string()
                .contains("no provider qualifies")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_reported_under_the_opencode_provider_id_trip_the_quota() {
        let dir = scratch("switch-alias");
        fs::create_dir_all(&dir).unwrap();
        let inbox = dir.join("arbiter-failures.jsonl");
        fs::write(
            &inbox,
            format!(
                "{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{}}}\n{{\"provider\":\"zai-coding-sleev\",\"at_ms\":{}}}\n{{\"provider\":\"nope\",\"at_ms\":{}}}\n",
                NOW, NOW - MIN, NOW
            ),
        )
        .unwrap();
        let cfg = config("");
        let clock = Clock::now(&cfg.arbiter).unwrap();
        let mut state = State::default();
        drain_failures_from(&inbox, &mut state, &cfg, &clock, NOW).unwrap();
        assert!(state.down.contains_key("zai-coding-plan"));
        assert!(!state.down.contains_key("zaleris"));
        assert!(fs::read_to_string(&inbox).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
