// ===========================================================================
// guard.rs — warn running agents before their quota is up, interrupt at stop.
//
// Runs on every daemon tick (see `commands/prompt.rs` → `tick_once`), after
// the quota readings are refreshed:
//
//     refresh ──▶ level per provider ──▶ running sessions, by provider
//            ──▶ synthetic warn (steered) at `warn_pct`
//            ──▶ synthetic stop + interrupt at `stop_pct`
//            ──▶ synthetic resume (steered) once the provider is back
//
// Every action is deduped per (session, provider, window, reset): one warn
// and one interrupt per window cycle, recorded in `guard.json`. When a
// provider drops back under `warn_pct`, its history is cleared — a session
// the guard stopped gets one "quota is back" message, closing the loop.
// The tick hands back the providers currently at a fresh stop level, so
// scheduled prompts aimed at them can be held instead of delivered
// (`hold_scheduled`).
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

use crate::config::{Config, RouteAt, RouteRule, Subagents};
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
    /// `(session id, provider id)` pairs the guard sent a resume message
    /// to this tick (a session it had stopped, now back under warn).
    pub resumed: Vec<(String, String)>,
    /// `(session id, provider id, target model)` triples the guard
    /// routed this tick via `[[quota.routes]]`.
    pub routed: Vec<(String, String, String)>,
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
    // A window that reset a moment ago resumes its stopped sessions even
    // before the fresh reading confirms it — that is the point.
    if cfg.quota.guard.resume_at_reset {
        resume_at_reset(state, ep, &sessions, snapshots, cfg, now_ms(), &mut report);
    }

    for session in &sessions {
        if let Some(model) = &session.model {
            let pid = canonical(&mut canon, ep, &model.provider)?;
            report
                .session_providers
                .insert(session.id.clone(), pid.clone());
        }
    }

    // Canonical provider id → running sessions. The provider ids are
    // cloned out of `report` so the map below can hand `report` back to
    // `resume_back` mutably.
    let mut running: BTreeMap<String, Vec<&ServerSession>> = BTreeMap::new();
    for session in sessions.iter().filter(|s| active.contains(&s.id)) {
        if let Some(pid) = report.session_providers.get(&session.id) {
            running.entry(pid.clone()).or_default().push(session);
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
        match snap.level {
            Level::Unknown => continue,
            Level::Ok => {
                resume_back(state, ep, &sessions, snap, cfg, now, &mut report);
                continue;
            }
            Level::Warn | Level::Stop => {}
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
            // Routing: when a `[[quota.routes]]` rule matches this
            // provider at this level, move the session before any
            // warning — the route message says where it now runs. A
            // routed (or stopped) cycle is never warned again.
            if let Some(rule) = route_for(cfg, session, &snap.provider, snap.level, snapshots) {
                let route_key = dedupe_key(session, &snap.provider, &window);
                let routed = state
                    .entries
                    .get(&route_key)
                    .is_some_and(|entry| entry.action == "route" || entry.action == "stop");
                if !routed && let Some((to_provider, to_model)) = rule.target() {
                    match server::switch_model(ep, &session.id, &to_provider, &to_model) {
                        Ok(()) => {
                            let template = cfg
                                .quota
                                .format
                                .get("route")
                                .unwrap_or(format::DEFAULT_ROUTE)
                                .to_owned();
                            let text = format::render_with(
                                &template,
                                snap,
                                now,
                                false,
                                &[("target", rule.model.as_str())],
                            );
                            if let Err(e) = server::synthetic(ep, &session.id, &text) {
                                eprintln!("✗ route notice {} failed: {e:#}", session.id);
                            }
                            eprintln!(
                                "🔀 routed {} ({}) → {}",
                                session.title.as_deref().unwrap_or(session.id.as_str()),
                                snap.provider,
                                rule.model
                            );
                            log_action(
                                now,
                                "route",
                                &session.id,
                                &snap.provider,
                                snap.pct().unwrap_or_default(),
                            );
                            report.routed.push((
                                session.id.clone(),
                                snap.provider.clone(),
                                rule.model.clone(),
                            ));
                            state.entries.insert(
                                route_key,
                                GuardEntry {
                                    action: "route".into(),
                                    pct: snap.pct().unwrap_or_default(),
                                    at_ms: now,
                                },
                            );
                            continue;
                        }
                        Err(e) => {
                            eprintln!("✗ route {} failed: {e:#}", session.id);
                            // not recorded — retried on the next tick
                        }
                    }
                }
            }
            let stop_wanted = snap.level == Level::Stop
                && !(is_subagent && cfg.quota.guard.subagents == Subagents::Warn);
            let key = dedupe_key(session, &snap.provider, &window);
            let already = state.entries.get(&key).is_some_and(|entry| {
                entry.action == "stop"
                    || entry.action == "route"
                    || (entry.action == "warn" && !stop_wanted)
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
                "⚠ {kind} {} ({}) — {} {}",
                session.title.as_deref().unwrap_or(session.id.as_str()),
                snap.provider,
                snap.label,
                format::fmt_pct(snap.pct().unwrap_or_default())
            );
            log_action(
                now,
                kind,
                &session.id,
                &snap.provider,
                snap.pct().unwrap_or_default(),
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

/// The provider is back under `warn_pct`: clear its guard history. A
/// session the guard *stopped* gets one "quota is back" message, closing
/// the stop/resume loop; warn-only history clears silently. A failed
/// send keeps the entry, so the next tick retries.
fn resume_back(
    state: &mut GuardState,
    ep: &Endpoint,
    sessions: &[ServerSession],
    snap: &QuotaSnapshot,
    cfg: &Config,
    now: i64,
    report: &mut TickReport,
) {
    let keys: Vec<String> = state
        .entries
        .keys()
        .filter(|key| key.split('|').nth(1) == Some(snap.provider.as_str()))
        .cloned()
        .collect();
    for key in keys {
        let action = state.entries.get(&key).map(|e| e.action.clone());
        if action.as_deref() == Some("stop") {
            let session_id = key.split('|').next().unwrap_or("").to_owned();
            // Resume only main sessions that still exist: a subagent
            // cannot continue on its own, and a closed session has
            // nobody to wake. Either way the entry clears — only a
            // failed send is retried on the next tick.
            if let Some(session) = sessions
                .iter()
                .find(|s| s.id == session_id && s.parent_id.is_none())
            {
                if send_resume(ep, session, snap, cfg, now, report) {
                    state.entries.remove(&key);
                }
            } else {
                state.entries.remove(&key);
            }
        } else {
            // warn-only history clears silently
            state.entries.remove(&key);
        }
    }
}

/// Send the resume message for one session. Returns false when the send
/// failed (the caller keeps the dedupe entry and retries next tick).
fn send_resume(
    ep: &Endpoint,
    session: &ServerSession,
    snap: &QuotaSnapshot,
    cfg: &Config,
    now: i64,
    report: &mut TickReport,
) -> bool {
    // A guard-level custom message wins over the template system; both
    // fall back to the built-in default.
    let template = cfg
        .quota
        .guard
        .resume_message
        .clone()
        .or_else(|| cfg.quota.format.get("resume").map(str::to_owned))
        .unwrap_or_else(|| format::DEFAULT_RESUME.to_owned());
    let text = format::render(&template, snap, now, false);
    if let Err(e) = server::synthetic(ep, &session.id, &text) {
        eprintln!("✗ resume {} failed: {e:#}", session.id);
        return false;
    }
    eprintln!(
        "✅ resumed {} ({}) — {} {}%",
        session.title.as_deref().unwrap_or(session.id.as_str()),
        snap.provider,
        snap.label,
        format::fmt_pct(snap.pct().unwrap_or_default())
    );
    log_action(
        now,
        "resume",
        &session.id,
        &snap.provider,
        snap.pct().unwrap_or_default(),
    );
    report
        .resumed
        .push((session.id.clone(), snap.provider.clone()));
    true
}

/// Stop entries whose window reset passed (plus one second) resume even
/// without a fresh Ok reading — unless the provider is *still* at stop
/// (say a weekly window burning), in which case the entry stays for the
/// level-based path. This is what makes an agent continue on its own a
/// moment after the limit resets.
fn resume_at_reset(
    state: &mut GuardState,
    ep: &Endpoint,
    sessions: &[ServerSession],
    snapshots: &[QuotaSnapshot],
    cfg: &Config,
    now: i64,
    report: &mut TickReport,
) {
    const RESUME_AFTER_MS: i64 = 1_000;
    let plan: Vec<(String, String, Option<i64>)> = state
        .entries
        .iter()
        .filter(|(_, entry)| entry.action == "stop")
        .map(|(key, _)| {
            // key = session|provider|window|resets_at_ms
            let fields: Vec<&str> = key.split('|').collect();
            (
                key.clone(),
                fields.first().copied().unwrap_or("").to_owned(),
                fields.get(3).and_then(|s| s.parse::<i64>().ok()),
            )
        })
        .collect();
    for (key, session_id, resets_at_ms) in plan {
        let Some(resets_at_ms) = resets_at_ms else {
            continue; // no reset known — the level-based path decides
        };
        if now < resets_at_ms + RESUME_AFTER_MS {
            continue;
        }
        let provider = key.split('|').nth(1).unwrap_or("").to_owned();
        // Still exhausted on another window? Wait for the reset of that
        // one (the level-based path resumes when it clears).
        if snapshots
            .iter()
            .any(|s| s.provider == provider && s.level == Level::Stop)
        {
            continue;
        }
        let Some(snap) = snapshots.iter().find(|s| s.provider == provider) else {
            continue; // no reading yet — the next tick has one
        };
        let Some(session) = sessions
            .iter()
            .find(|s| s.id == session_id && s.parent_id.is_none())
        else {
            state.entries.remove(&key); // session gone — nobody to wake
            continue;
        };
        if send_resume(ep, session, snap, cfg, now, report) {
            state.entries.remove(&key);
        }
    }
}

// ---------------------------------------------------------------------------
// The guard's own log: one line per action, `<state>/guard.log`
// ---------------------------------------------------------------------------

/// Rotate under half a megabyte; the previous file becomes `guard.log.1`.
const LOG_MAX: u64 = 512 * 1024;

/// Append one action line. Best-effort: a broken log never breaks a tick
/// or a guard action, so the caller ignores the result. Under `cfg(test)`
/// the shared state dir stays untouched — [`Self::log_action_at`] is the
/// testable core.
fn log_action(now: i64, kind: &str, session_id: &str, provider: &str, pct: f64) {
    #[cfg(test)]
    {
        let _ = (now, kind, session_id, provider, pct);
    }
    #[cfg(not(test))]
    if let Ok(dir) = state_dir() {
        log_action_at(&dir, now, kind, session_id, provider, pct);
    }
}

/// The real append, pointed at an explicit dir so tests can isolate it.
fn log_action_at(dir: &Path, now: i64, kind: &str, session_id: &str, provider: &str, pct: f64) {
    let path = dir.join("guard.log");
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > LOG_MAX
    {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let line = match jiff::Timestamp::from_millisecond(now) {
        Ok(ts) => format!("{ts}\t{kind}\t{session_id}\t{provider}\t{pct:.1}\n"),
        Err(_) => format!("{now}\t{kind}\t{session_id}\t{provider}\t{pct:.1}\n"),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
}

/// The last `n` lines of the guard log, oldest first, as
/// `(time, kind, session id, provider, pct)` tuples.
pub fn read_log(n: usize) -> Vec<(String, String, String, String, String)> {
    let Ok(dir) = state_dir() else {
        return Vec::new();
    };
    read_log_at(&dir.join("guard.log"), n)
}

/// [`read_log`] against an explicit file.
fn read_log_at(path: &Path, n: usize) -> Vec<(String, String, String, String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..]
        .iter()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            Some((
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
                parts.next().unwrap_or("").to_owned(),
            ))
        })
        .collect()
}

/// The route for this session on this provider at this level. Rules for
/// this session (`session` / `title`) are tried before the global ones,
/// file order within each group; `warn` routes also fire at stop. A
/// target whose provider already reads warn or stop is skipped — one
/// with no reading counts as healthy — so a chain `zai → zaleris →
/// openkodo` is three rules that walk themselves.
fn route_for<'a>(
    cfg: &'a Config,
    session: &ServerSession,
    provider: &str,
    level: Level,
    snapshots: &[QuotaSnapshot],
) -> Option<&'a RouteRule> {
    let fires = |rule: &RouteRule| {
        rule.from == provider
            && match rule.at {
                RouteAt::Warn => level >= Level::Warn,
                RouteAt::Stop => level == Level::Stop,
            }
            && rule.matches_session(&session.id, session.title.as_deref())
    };
    let healthy = |rule: &RouteRule| {
        rule.target().is_some_and(|(to, _)| {
            snapshots
                .iter()
                .find(|s| s.provider == to)
                .is_none_or(|s| matches!(s.level, Level::Ok | Level::Unknown))
        })
    };
    let mut candidates: Vec<&RouteRule> = cfg.quota.routes.iter().filter(|r| fires(r)).collect();
    // Stable sort: the scoped rules move to the front, file order kept.
    candidates.sort_by_key(|rule| !rule.scoped());
    candidates.into_iter().find(|rule| healthy(rule))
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
                ("POST /api/session/ses_1/model", "200 OK", "{}"),
                ("POST /api/session/ses_2/model", "200 OK", "{}"),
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
        snap_with_resets(pct, 1_798_616_886_541)
    }

    /// A snapshot with a chosen window reset, so tests can place the
    /// reset in the past or the future.
    fn snap_with_resets(pct: f64, resets_at_ms: i64) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty("zai-coding-plan", "GLM");
        s.windows = vec![WindowStat {
            name: "5h".into(),
            used_pct: pct,
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            resets_at_ms: Some(resets_at_ms),
            primary: true,
            level: Level::Unknown,
            display: false,
        }];
        s.fetched_at_ms = Some(now_ms());
        s.classify(
            &crate::config::Thresholds {
                warn_pct: 97.0,
                stop_pct: 99.0,
                ..Default::default()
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

    #[test]
    fn a_stopped_session_is_resumed_once_the_quota_is_back() {
        let mock = mock();
        let cfg = Config::default();
        let mut state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([(
                "ses_1|zai-coding-plan|5h|1798616886541".to_owned(),
                GuardEntry {
                    action: "stop".into(),
                    pct: 99.4,
                    at_ms: now_ms() - 1_000,
                },
            )]),
        };
        let snapshots = vec![snap(10.0)];
        let report = act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        assert_eq!(
            report.resumed,
            vec![("ses_1".to_owned(), "zai-coding-plan".to_owned())]
        );
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        assert!(state.entries.is_empty(), "{:?}", state.entries);
        let sent = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/synthetic"))
            .unwrap();
        assert!(sent.contains("quota is back"), "{sent}");
        // The history is cleared, so nothing more is sent: a second pass
        // on the same healthy reading stays quiet.
        act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
    }

    #[test]
    fn warn_history_clears_silently_when_the_quota_is_back() {
        let mock = mock();
        let cfg = Config::default();
        let mut state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([
                (
                    "ses_1|zai-coding-plan|5h|1798616886541".to_owned(),
                    GuardEntry {
                        action: "warn".into(),
                        pct: 97.5,
                        at_ms: now_ms() - 1_000,
                    },
                ),
                (
                    "ses_1|zai-coding-plan|5h|0".to_owned(),
                    GuardEntry {
                        action: "warn".into(),
                        pct: 98.0,
                        at_ms: now_ms() - 2_000,
                    },
                ),
            ]),
        };
        let snapshots = vec![snap(10.0)];
        act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        // No message for a warn-only history.
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 0);
        assert!(state.entries.is_empty());
    }

    #[test]
    fn a_stopped_subagent_clears_without_a_resume_message() {
        let mock = mock();
        let cfg = Config::default();
        let mut state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([(
                "ses_2|zai-coding-plan|5h|1798616886541".to_owned(),
                GuardEntry {
                    action: "stop".into(),
                    pct: 99.4,
                    at_ms: now_ms() - 1_000,
                },
            )]),
        };
        let snapshots = vec![snap(10.0)];
        let report = act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        assert_eq!(report.resumed, Vec::<(String, String)>::new());
        assert_eq!(hits(&mock, "synthetic"), 0);
        assert!(state.entries.is_empty());
    }

    #[test]
    fn a_failed_resume_keeps_the_entry_for_the_next_tick() {
        // No synthetic route for ses_3: posting there fails.
        let mock = mock();
        let cfg = Config::default();
        let mut state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([(
                "ses_3|zai-coding-plan|5h|1798616886541".to_owned(),
                GuardEntry {
                    action: "stop".into(),
                    pct: 99.4,
                    at_ms: now_ms() - 1_000,
                },
            )]),
        };
        let snapshots = vec![snap(10.0)];
        let report = act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        assert_eq!(report.resumed, Vec::<(String, String)>::new());
        assert_eq!(state.entries.len(), 1, "the entry must survive");
    }

    #[test]
    fn the_action_log_round_trips_and_rotates() {
        let dir = std::env::temp_dir().join(format!("mdrv-oc-guard-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        log_action_at(&dir, now_ms(), "warn", "ses_x", "zai-coding-plan", 97.5);
        log_action_at(&dir, now_ms(), "resume", "ses_x", "zai-coding-plan", 10.0);
        let log = read_log_at(&dir.join("guard.log"), 5);
        assert_eq!(log.len(), 2);
        assert_eq!(
            (log[0].1.as_str(), log[0].3.as_str()),
            ("warn", "zai-coding-plan")
        );
        assert_eq!(log[1].1, "resume");
        assert_eq!(read_log_at(&dir.join("guard.log"), 1).len(), 1);

        // Over the rotation size, the next line moves the old file aside.
        std::fs::write(dir.join("guard.log"), vec![b'x'; LOG_MAX as usize + 1]).unwrap();
        log_action_at(&dir, now_ms(), "stop", "ses_y", "openkodo", 100.0);
        assert!(dir.join("guard.log.1").exists());
        assert_eq!(read_log_at(&dir.join("guard.log"), 5).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stopped_session_continues_a_second_after_the_reset() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        let resets = now_ms() - 2_000;
        state.entries.insert(
            format!("ses_1|zai-coding-plan|5h|{resets}"),
            GuardEntry {
                action: "stop".into(),
                pct: 99.4,
                at_ms: resets,
            },
        );
        let snapshots = vec![snap(10.0)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(
            report.resumed,
            vec![("ses_1".to_owned(), "zai-coding-plan".to_owned())]
        );
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        assert!(state.entries.is_empty());
        // The level pass must not send a second "quota is back".
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
    }

    #[test]
    fn the_reset_resume_waits_while_the_provider_is_still_at_stop() {
        let mock = mock();
        let ep = ep(&mock);
        let cfg = Config::default();
        let mut state = GuardState::default();
        let resets = now_ms() - 2_000;
        state.entries.insert(
            format!("ses_1|zai-coding-plan|5h|{resets}"),
            GuardEntry {
                action: "stop".into(),
                pct: 99.4,
                at_ms: resets,
            },
        );
        // Same cycle, still stop (say a weekly window burning): the
        // reset passed but the provider never dipped — the entry stays,
        // ses_1 gets nothing, and the fresh cycle still warns ses_2.
        let snapshots = vec![snap_with_resets(100.0, resets)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert!(report.resumed.is_empty());
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 0);
        assert!(
            state
                .entries
                .contains_key(&format!("ses_1|zai-coding-plan|5h|{resets}"))
        );
        assert_eq!(hits(&mock, "post /api/session/ses_2/synthetic"), 1);
    }

    #[test]
    fn a_custom_resume_message_wins() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.guard.resume_message =
            Some("back online for {label} — you may continue".to_owned());
        let mut state = GuardState::default();
        let resets = now_ms() - 2_000;
        state.entries.insert(
            format!("ses_1|zai-coding-plan|5h|{resets}"),
            GuardEntry {
                action: "stop".into(),
                pct: 99.4,
                at_ms: resets,
            },
        );
        let snapshots = vec![snap(10.0)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        let sent = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/synthetic"))
            .unwrap();
        // The request log is lowercased.
        assert!(
            sent.contains("back online for glm — you may continue"),
            "{sent}"
        );
    }

    #[test]
    fn a_route_moves_a_running_session_to_the_target_model() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![RouteRule {
            from: "zai-coding-plan".into(),
            at: RouteAt::Warn,
            model: "zaleris/deepseek-v4.1-flash-1214".into(),
            session: None,
            title: None,
        }];
        let mut state = GuardState::default();
        // 97.5 % is warn — a warn-level route fires already.
        let snapshots = vec![snap(97.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(report.routed.len(), 2, "{:?}", report.routed);
        assert_eq!(
            report.routed[0],
            (
                "ses_1".to_owned(),
                "zai-coding-plan".to_owned(),
                "zaleris/deepseek-v4.1-flash-1214".to_owned()
            )
        );
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_2/model"), 1);
        let switch = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/model"))
            .unwrap();
        assert!(switch.contains(r#""providerid":"zaleris""#), "{switch}");
        assert!(switch.contains("deepseek-v4.1-flash-1214"));
        // The route notice names the target; no warn was sent.
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
        let notice = mock
            .requests()
            .into_iter()
            .find(|r| r.contains("post /api/session/ses_1/synthetic"))
            .unwrap();
        assert!(notice.contains("switched to zaleris/deepseek-v4.1-flash-1214"));
        // A second tick routes nothing further.
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_1/model"), 1);
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
    }

    #[test]
    fn a_stop_route_waits_for_the_stop_threshold() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![RouteRule {
            from: "zai-coding-plan".into(),
            at: RouteAt::Stop,
            model: "zaleris/deepseek-v4.1-flash-1214".into(),
            session: None,
            title: None,
        }];
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert!(report.routed.is_empty());
        assert_eq!(hits(&mock, "/model"), 0);
        // The plain warn pass still runs.
        assert_eq!(hits(&mock, "post /api/session/ses_1/synthetic"), 1);
    }

    #[test]
    fn an_idle_session_is_never_routed() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![RouteRule {
            from: "zai-coding-plan".into(),
            at: RouteAt::Warn,
            model: "zaleris/m2".into(),
            session: None,
            title: None,
        }];
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "post /api/session/ses_3/model"), 0);
    }

    /// A reading for another provider, same shape as `snap`.
    fn reading(provider: &str, label: &str, pct: f64) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty(provider, label);
        s.windows = vec![WindowStat {
            name: "daily".into(),
            used_pct: pct,
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            resets_at_ms: Some(1_798_675_200_000),
            primary: true,
            level: Level::Unknown,
            display: false,
        }];
        s.fetched_at_ms = Some(now_ms());
        s.classify(
            &crate::config::Thresholds {
                warn_pct: 97.0,
                stop_pct: 99.0,
                ..Default::default()
            },
            300,
            now_ms(),
        );
        s
    }

    /// The provider a session's model was switched to, from the mock's log.
    fn switched_to(mock: &MockServer, session: &str) -> Option<String> {
        let needle = format!("post /api/session/{session}/model");
        let req = mock.requests().into_iter().find(|r| r.contains(&needle))?;
        let start = req.find("\"providerid\":\"")? + "\"providerid\":\"".len();
        Some(req[start..].split('"').next().unwrap_or("").to_owned())
    }

    #[test]
    fn a_session_rule_beats_the_global_one() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![
            RouteRule {
                from: "zai-coding-plan".into(),
                at: RouteAt::Warn,
                model: "openkodo/m1".into(),
                session: None,
                title: None,
            },
            RouteRule {
                from: "zai-coding-plan".into(),
                at: RouteAt::Warn,
                model: "zaleris/m2".into(),
                session: None,
                title: Some("dev".into()),
            },
        ];
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(report.routed.len(), 2);
        // ses_1 is "dev": its own rule wins. ses_2 is "sub": the global one.
        assert_eq!(switched_to(&mock, "ses_1").as_deref(), Some("zaleris"));
        assert_eq!(switched_to(&mock, "ses_2").as_deref(), Some("openkodo"));
    }

    #[test]
    fn a_session_rule_by_id_applies_only_there() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![RouteRule {
            from: "zai-coding-plan".into(),
            at: RouteAt::Warn,
            model: "zaleris/m2".into(),
            session: Some("ses_2".into()),
            title: None,
        }];
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5)];
        let report = act(&mut state, &ep, &cfg, &snapshots).unwrap();
        assert_eq!(report.routed.len(), 1);
        assert_eq!(switched_to(&mock, "ses_1"), None);
        assert_eq!(switched_to(&mock, "ses_2").as_deref(), Some("zaleris"));
    }

    #[test]
    fn a_route_skips_a_target_that_already_reads_warn() {
        let first = mock();
        let ep1 = ep(&first);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![
            RouteRule {
                from: "zai-coding-plan".into(),
                at: RouteAt::Warn,
                model: "zaleris/m2".into(),
                session: None,
                title: None,
            },
            RouteRule {
                from: "zai-coding-plan".into(),
                at: RouteAt::Warn,
                model: "openkodo/m1".into(),
                session: None,
                title: None,
            },
        ];
        // Zaleris reads warn too: the chain walks on to the next rule.
        let mut state = GuardState::default();
        let snapshots = vec![snap(97.5), reading("zaleris", "Zaleris", 97.5)];
        let report = act(&mut state, &ep1, &cfg, &snapshots).unwrap();
        assert_eq!(report.routed.len(), 2);
        assert_eq!(switched_to(&first, "ses_1").as_deref(), Some("openkodo"));
        // Every target busy: no route, and the plain warning goes out.
        let mock2 = mock();
        let ep2 = ep(&mock2);
        let mut state = GuardState::default();
        let snapshots = vec![
            snap(97.5),
            reading("zaleris", "Zaleris", 97.5),
            reading("openkodo", "Kodo", 98.0),
        ];
        let report = act(&mut state, &ep2, &cfg, &snapshots).unwrap();
        assert!(report.routed.is_empty());
        assert_eq!(hits(&mock2, "post /api/session/ses_1/synthetic"), 1);
        assert_eq!(hits(&mock2, "post /api/session/ses_1/model"), 0);
    }

    #[test]
    fn a_chain_walks_rule_by_rule() {
        let mock = mock();
        let ep = ep(&mock);
        let mut cfg = Config::default();
        cfg.quota.routes = vec![
            RouteRule {
                from: "zai-coding-plan".into(),
                at: RouteAt::Warn,
                model: "zaleris/m2".into(),
                session: None,
                title: None,
            },
            RouteRule {
                from: "zaleris".into(),
                at: RouteAt::Warn,
                model: "openkodo/m1".into(),
                session: None,
                title: None,
            },
        ];
        let sessions = server::sessions(&ep, 100).unwrap();
        let ses_1 = sessions.iter().find(|s| s.id == "ses_1").unwrap();
        let snapshots = vec![snap(97.5), reading("zaleris", "Zaleris", 97.5)];
        // zai at warn, zaleris busy too: no healthy target.
        assert!(route_for(&cfg, ses_1, "zai-coding-plan", Level::Warn, &snapshots).is_none());
        // The session now runs zaleris, which just crossed warn: on to
        // openkodo (no reading counts as healthy).
        let next = route_for(&cfg, ses_1, "zaleris", Level::Warn, &snapshots).unwrap();
        assert_eq!(next.model, "openkodo/m1");
        // Below warn nothing fires.
        assert!(route_for(&cfg, ses_1, "zaleris", Level::Ok, &snapshots).is_none());
    }

    #[test]
    fn an_unknown_level_touches_no_history() {
        let mock = mock();
        let cfg = Config::default();
        let mut state = GuardState {
            schema: SCHEMA,
            entries: BTreeMap::from([(
                // A future reset: the reset-time path must not fire yet.
                format!("ses_1|zai-coding-plan|5h|{}", now_ms() + 60_000),
                GuardEntry {
                    action: "stop".into(),
                    pct: 99.4,
                    at_ms: now_ms() - 1_000,
                },
            )]),
        };
        let unknown = QuotaSnapshot::empty("zai-coding-plan", "GLM");
        let snapshots = vec![unknown];
        act(&mut state, &ep(&mock), &cfg, &snapshots).unwrap();
        assert_eq!(hits(&mock, "synthetic"), 0);
        assert_eq!(state.entries.len(), 1);
    }
}
