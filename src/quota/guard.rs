// ===========================================================================
// guard.rs — warn running agents before their quota is up, interrupt at stop.
//
// Runs on every daemon tick (see `commands/prompt.rs` → `tick_once`), after
// the quota readings are refreshed:
//
//     refresh ──▶ level per provider ──▶ running sessions, by provider
//            ──▶ synthetic warn (steered) at `warn_pct`
//            ──▶ synthetic stop + interrupt at `stop_pct`
//
// Every action is deduped per (session, provider, window, reset): one warn
// and one interrupt per window cycle, recorded in `guard.json`. The tick
// hands back the providers currently at a fresh stop level, so scheduled
// prompts aimed at them can be held instead of delivered (`hold_scheduled`).
//
// A synthetic message *starts* an idle session, so only sessions from
// `GET /api/session/active` are ever touched. Sessions reach their source
// through the server's canonical provider id (`zai-coding-sleev` →
// `zai-coding-plan`), which is why the match here is on the snapshot's
// provider id alone — spec aliases are a CLI-selection convenience.
// ===========================================================================

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Config, Subagents};
use crate::error::{Error, Result};
use crate::quota::format;
use crate::quota::snapshot::{Level, QuotaSnapshot, SCHEMA, WindowStat, state_dir};
use crate::quota::source;
use crate::schedule::now_ms;
use crate::server::{self, Endpoint, ServerSession};

/// How long a dedupe entry is kept; a fresh window cycle gets a new key
/// (the reset timestamp is part of the key), so nothing meaningful is lost.
const PRUNE_MS: i64 = 7 * 24 * 3600 * 1000;

/// What the tick did and knows, handed to `tick_once` for job holding.
#[derive(Debug, Default)]
pub struct TickReport {
    /// `(provider id, label)` pairs whose fresh reading is at stop.
    pub stopped: Vec<(String, String)>,
    /// `session id → canonical provider id` for every session the server
    /// listed (running or not) that carries a model.
    pub session_providers: BTreeMap<String, String>,
}

/// One daemon tick. Never fails the tick: every problem is logged and the
/// report carries what was learnable.
pub fn tick() -> TickReport {
    match run() {
        Ok(report) => report,
        Err(e) => {
            eprintln!("⚠ quota guard: {e:#}");
            TickReport::default()
        }
    }
}

fn run() -> Result<TickReport> {
    let cfg = Config::load()?;
    if !cfg.quota.guard.enabled {
        return Ok(TickReport::default());
    }
    let ep = server::resolve_endpoint(None)?;
    let config_path = crate::config::config_path()?;
    let sources = source::load(&cfg, &config_path)?;
    let snapshots = source::refresh_stale(&sources, &cfg, true)?;
    let mut state = GuardState::load()?;
    let report = act(&mut state, &ep, &cfg, &snapshots)?;
    state.save()?;
    Ok(report)
}

/// The whole guard decision, given fresh inputs. Split from [`run`] so tests
/// can drive it with a mock server and an in-memory state.
fn act(
    state: &mut GuardState,
    ep: &Endpoint,
    cfg: &Config,
    snapshots: &[QuotaSnapshot],
) -> Result<TickReport> {
    let active: BTreeSet<String> = server::active_session_ids(ep)?.into_iter().collect();
    let sessions = server::sessions(ep, 100)?;

    // session id → canonical provider id (for every listed session that
    // carries a model; running or idle, both are useful to callers).
    let mut canon: BTreeMap<String, String> = BTreeMap::new();
    let mut report = TickReport::default();
    for session in &sessions {
        if let Some(model) = &session.model {
            let pid = canonical(&mut canon, ep, &model.provider)?;
            report
                .session_providers
                .insert(session.id.clone(), pid.clone());
        }
    }

    // Canonical provider id → running sessions.
    let mut running: BTreeMap<&str, Vec<&ServerSession>> = BTreeMap::new();
    for session in sessions.iter().filter(|s| active.contains(&s.id)) {
        if let Some(pid) = report.session_providers.get(&session.id) {
            running.entry(pid.as_str()).or_default().push(session);
        }
    }

    let now = now_ms();
    state.prune(now);

    for snap in snapshots {
        if snap.stale {
            continue;
        }
        if snap.level == Level::Stop {
            report
                .stopped
                .push((snap.provider.clone(), snap.label.clone()));
        }
        if snap.level == Level::Ok || snap.level == Level::Unknown {
            continue;
        }
        let Some(window) = snap.primary().map(WindowRef::from) else {
            continue;
        };
        for session in running.get(snap.provider.as_str()).into_iter().flatten() {
            // Subagent policy: warn-only by default — a subagent cannot
            // re-plan its work, so it is never interrupted.
            let is_subagent = session.parent_id.is_some();
            if is_subagent && cfg.quota.guard.subagents == Subagents::Ignore {
                continue;
            }
            let stop_wanted = snap.level == Level::Stop
                && !(is_subagent && cfg.quota.guard.subagents == Subagents::Warn);
            let key = dedupe_key(session, &snap.provider, &window);
            let already = state.entries.get(&key).is_some_and(|entry| {
                entry.action == "stop" || (entry.action == "warn" && !stop_wanted)
            });
            if already {
                continue;
            }
            let (template_name, builtin, kind) = if stop_wanted {
                ("stop", format::DEFAULT_STOP, "stop")
            } else {
                ("warn", format::DEFAULT_WARN, "warn")
            };
            let template = cfg
                .quota
                .format
                .get(template_name)
                .unwrap_or(builtin)
                .to_owned();
            let text = format::render(&template, snap, now, false);
            if let Err(e) = server::synthetic(ep, &session.id, &text) {
                eprintln!("✗ {kind} {} failed: {e:#}", session.id);
                continue; // not recorded — retried on the next tick
            }
            eprintln!(
                "⚠ {kind} {} ({}) — {} {}%",
                session.title.as_deref().unwrap_or(session.id.as_str()),
                snap.provider,
                snap.label,
                format::fmt_pct(snap.pct().unwrap_or_default())
            );
            if stop_wanted && let Err(e) = server::interrupt(ep, &session.id) {
                eprintln!("✗ interrupt {} failed: {e:#}", session.id);
            }
            state.entries.insert(
                key,
                GuardEntry {
                    action: kind.to_owned(),
                    pct: snap.pct().unwrap_or_default(),
                    at_ms: now,
                },
            );
        }
    }
    Ok(report)
}

/// One dedupe entry per (session, provider, window, reset): the reset
/// timestamp in the key means a new window cycle warns again.
fn dedupe_key(session: &ServerSession, provider: &str, window: &WindowRef) -> String {
    format!(
        "{}|{}|{}|{}",
        session.id,
        provider,
        window.name,
        window.resets_at_ms.unwrap_or(0)
    )
}

/// The narrow window view `dedupe_key` needs.
struct WindowRef {
    name: String,
    resets_at_ms: Option<i64>,
}

impl From<&WindowStat> for WindowRef {
    fn from(w: &WindowStat) -> Self {
        Self {
            name: w.name.clone(),
            resets_at_ms: w.resets_at_ms,
        }
    }
}

/// The provider's id as the server canonicalizes it (e.g.
/// `zai-coding-sleev` → `zai-coding-plan`); unknown providers map to
/// themselves. Cached per tick.
fn canonical(
    canon: &mut BTreeMap<String, String>,
    ep: &Endpoint,
    provider: &str,
) -> Result<String> {
    if let Some(c) = canon.get(provider) {
        return Ok(c.clone());
    }
    let c = match server::get_data_on(ep, &format!("/api/provider/{provider}")) {
        Ok(data) => data
            .get("canonical")
            .and_then(|v| v.as_str())
            .unwrap_or(provider)
            .to_owned(),
        Err(_) => provider.to_owned(),
    };
    canon.insert(provider.to_owned(), c.clone());
    Ok(c)
}

// ---------------------------------------------------------------------------
// Dedupe state: `guard.json` in the state dir
// ---------------------------------------------------------------------------

/// `{"action": "warn" | "stop", "pct": 97.0, "at_ms": ...}` per dedupe key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardEntry {
    pub action: String,
    pub pct: f64,
    pub at_ms: i64,
}

/// The persisted dedupe state. Single writer (the daemon is
/// single-instance), so a plain atomic write suffices — no lock file.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct GuardState {
    pub schema: u32,
    pub entries: BTreeMap<String, GuardEntry>,
}

impl GuardState {
    fn path() -> Result<PathBuf> {
        Ok(state_dir()?.join("guard.json"))
    }

    fn load() -> Result<GuardState> {
        Self::load_from(&Self::path()?)
    }

    fn load_from(path: &Path) -> Result<GuardState> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut state: GuardState =
                    serde_json::from_str(&text).map_err(|e| Error::InvalidInput {
                        msg: format!("{} is corrupt: {e}", path.display()),
                    })?;
                state.schema = SCHEMA;
                Ok(state)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GuardState {
                schema: SCHEMA,
                entries: BTreeMap::new(),
            }),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(|e| Error::InvalidInput {
            msg: format!("serializing the guard state failed: {e}"),
        })?;
        std::fs::write(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Drop entries older than a week; window cycles carry the reset in the
    /// key, so this is only housekeeping.
    fn prune(&mut self, now: i64) {
        self.entries.retain(|_, e| now - e.at_ms < PRUNE_MS);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::MockServer;
    use pretty_assertions::assert_eq;

    /// One running session `ses_1` on `zai-coding-sleev` (canonical →
    /// `zai-coding-plan`), one subagent `ses_2` on the same provider, one
    /// idle session `ses_3` — the idle one must never be touched.
    fn mock() -> MockServer {
        MockServer::with_routes(
            routes(&[
                (
                    "GET /api/session/active",
                    "200 OK",
                    r#"{"data":{"ses_1":{"type":"running"},"ses_2":{"type":"running"}}}"#,
                ),
                (
                    "GET /api/session",
                    "200 OK",
                    r#"{"data":[
                        {"id":"ses_1","title":"dev","model":{"providerID":"zai-coding-sleev","id":"glm-5.3"},"parentID":null},
                        {"id":"ses_2","title":"sub","model":{"providerID":"zai-coding-plan","id":"glm-5.3"},"parentID":"ses_1"},
                        {"id":"ses_3","title":"idle","model":{"providerID":"zai-coding-plan","id":"glm-5.3"},"parentID":null}
                    ]}"#,
                ),
                (
                    "GET /api/provider/zai-coding-sleev",
                    "200 OK",
                    r#"{"data":{"canonical":"zai-coding-plan"}}"#,
                ),
                ("POST /api/session/ses_1/synthetic", "200 OK", "{}"),
                ("POST /api/session/ses_2/synthetic", "200 OK", "{}"),
                ("POST /api/session/ses_1/interrupt", "200 OK", "{}"),
            ]),
            &[],
        )
    }

    /// Own the route strings for `with_routes`.
    fn routes(items: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        items
            .iter()
            .map(|&(a, b, c)| (a.to_owned(), b.to_owned(), c.to_owned()))
            .collect()
    }

    fn ep(mock: &MockServer) -> Endpoint {
        Endpoint {
            base: mock.url(""),
            password: None,
        }
    }

    fn snap(pct: f64) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty("zai-coding-plan", "GLM");
        s.windows = vec![WindowStat {
            name: "5h".into(),
            used_pct: pct,
            used: None,
            limit: None,
            unit: None,
            resets_at_ms: Some(1_798_616_886_541),
            primary: true,
            level: Level::Unknown,
        }];
        s.fetched_at_ms = Some(now_ms());
        s.classify(
            &crate::config::Thresholds {
                warn_pct: 97.0,
                stop_pct: 99.0,
            },
            300,
            now_ms(),
        );
        s
    }

    /// How many times the synthetic endpoint of a session was hit.
    fn hits(mock: &MockServer, needle: &str) -> usize {
        mock.requests()
            .iter()
            .filter(|r| r.contains(needle))
            .count()
    }

    #[test]
    fn warn_reaches_running_sessions_once_per_window() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_2/synthetic"), 1);
        assert_eq!(report.stopped, Vec::<(String, String)>::new());
        assert_eq!(report.session_providers["ses_1"], "zai-coding-plan");
        assert!(state.entries.keys().any(|k| k.starts_with("ses_1|")));
        // A second pass is quiet — the window has not reset.
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        // The idle session was never touched at all.
        assert_eq!(hits(&mock, "post /api/session/ses_3"), 0);
    }

    #[test]
    fn warn_text_is_the_rendered_template() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        let sent = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/synthetic"))
            .unwrap();
        assert!(sent.contains("\"delivery\":\"steer\""), "{sent}");
        // The request log is lowercased, so compare against lowercase text.
        assert!(sent.contains("glm quota is at 97.5%"), "{sent}");
    }

    #[test]
    fn stop_level_interrupts_the_main_session_but_not_a_subagent() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default(); // subagents: Warn
        let mut state = GuardState::default();
        let snapshots = vec![snap(99.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(
            report.stopped,
            vec![("zai-coding-plan".to_owned(), "GLM".to_owned())]
        );
        assert_eq!(hits(&mock, "post /api/session/ses_1/interrupt"), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_2/interrupt"), 0);
        // The subagent still got a (warn-shaped) message.
        assert_eq!(hits(&mock, "post /api/session/ses_2/synthetic"), 1);
        // Second pass: no further interrupts.
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/interrupt"), 1);
    }

    #[test]
    fn subagent_policy_interrupt_interrupts_everyone() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.guard.subagents = Subagents::Interrupt;
        let mut state = GuardState::default();
        let snapshots = vec![snap(99.5)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_2/interrupt"), 1);
    }

    #[test]
    fn subagent_policy_ignore_touches_no_subagent() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.guard.subagents = Subagents::Ignore;
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_2/synthetic"), 0);
    }

    #[test]
    fn a_stop_that_came_without_a_warn_skips_the_warn_text() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        // Straight to stop (daemon started late): one stop message, no warn.
        let snapshots = vec![snap(99.5)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        let sent = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/synthetic"))
            .unwrap();
        assert!(sent.contains("stop now"), "{sent}");
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
    }

    #[test]
    fn stale_readings_do_not_act() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        let mut s = snap(99.5);
        s.stale = true;
        let report = act(&mut state, &ep, &cfg, &[s]).unwrap();
        assert!(report.stopped.is_empty());
        assert_eq!(hits(&mock, "synthetic"), 0);
    }

    #[test]
    fn a_failed_send_is_not_deduped() {
        let bad = MockServer::with_routes(
            routes(&[
                (
                    "GET /api/session/active",
                    "200 OK",
                    r#"{"data":{"ses_1":{"type":"running"}}}"#,
                ),
                (
                    "GET /api/session",
                    "200 OK",
                    r#"{"data":[{"id":"ses_1","model":{"providerID":"zai-coding-plan","id":"m"}}]}"#,
                ),
                (
                    "POST /api/session/ses_1/synthetic",
                    "500 Internal Server Error",
                    "nope",
                ),
            ]),
            &[],
        );
        let cfg = Config::default();
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        act(&mut state, &ep(&bad), &cfg, &snapshots).unwrap();
        assert!(state.entries.is_empty(), "failed sends are not recorded");
        // A later success retries.
        let mock2 = mock();
        act(&mut state, &ep(&mock2), &cfg, &snapshots).unwrap();
        assert_eq!(state.entries.len(), 2);
    }

    #[test]
    fn state_round_trips_through_a_file() {
        let dir = std::env::temp_dir().join(format!("mdrv-oc-guard-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("guard.json");
        let state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([(
                "ses_1|zai-coding-plan|5h|1798616886541".to_owned(),
                GuardEntry {
                    action: "warn".into(),
                    pct: 97.5,
                    at_ms: 1_000,
                },
            )]),
        };
        std::fs::write(&path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
        let loaded = GuardState::load_from(&path).unwrap();
        assert_eq!(loaded.entries, state.entries);
        let mut pruned = state.clone();
        pruned.prune(now_ms() + PRUNE_MS + 1);
        assert!(pruned.entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
