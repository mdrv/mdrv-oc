// ---------------------------------------------------------------------------
// commands/arbiter.rs — the `mdrv-oc arbiter` family: what the policy picks
// (`pick`), why (`explain`), what the daemon is doing about it (`status`),
// taking a provider out (`fail`), moving one session by hand (`switch`),
// installing the OpenCode failover plugin (`plugin`), and forgetting what
// the arbiter remembers (`reset`).
//
// `pick` and `explain` only read: the daemon is what moves sessions and
// patches the agents' default model. Their live decision carries the daemon's
// marks (held-out providers, down marks) so callers see the true pick; with
// `--at` they are pure policy — the marks are left out, since they record
// what happened rather than what the schedule says.
//
// Exit code as with `quota`: 0 a model was picked, 5 nothing qualifies.
// ---------------------------------------------------------------------------

use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::Result;

use mdrv_oc::Error;
use mdrv_oc::config::{ArbiterConfig, Config};
use mdrv_oc::quota::arbiter::enforce::{self, State};
use mdrv_oc::quota::arbiter::probe;
use mdrv_oc::quota::arbiter::{
    BurnMark, Candidate, Clock, Decision, Down, Held, Pick, WindowView, burn_condition,
    burn_urgency, down_until_text, evaluate_with,
};
use mdrv_oc::quota::format::{fmt_amount, fmt_pct};
use mdrv_oc::quota::snapshot::QuotaSnapshot;
use mdrv_oc::schedule;

use super::Output;

// ---------------------------------------------------------------------------
// pick / explain
// ---------------------------------------------------------------------------

/// `arbiter pick [--at WHEN]` — the model the policy picks, as
/// `provider/model` on one line (the decision as JSON).
pub(crate) fn cmd_arbiter_pick(at: Option<&str>, out: Output) -> Result<i32> {
    let cfg = Config::load()?;
    let look = look(&cfg, at, false)?;
    let decision = evaluate_with(
        &cfg.arbiter,
        &look.clock,
        &look.snapshots,
        &look.held,
        &look.down,
        &look.burn,
    );
    out.emit(&decision, || {
        println!(
            "{}",
            decision
                .pick
                .as_ref()
                .map(Pick::model_ref)
                .unwrap_or_else(|| "none".to_owned())
        );
    });
    Ok(if decision.pick.is_some() { 0 } else { 5 })
}

/// `arbiter explain [--at WHEN]` — the same decision, with every
/// candidate's verdict and reasons.
pub(crate) fn cmd_arbiter_explain(at: Option<&str>, out: Output) -> Result<i32> {
    let cfg = Config::load()?;
    let look = look(&cfg, at, false)?;
    let decision = evaluate_with(
        &cfg.arbiter,
        &look.clock,
        &look.snapshots,
        &look.held,
        &look.down,
        &look.burn,
    );
    out.emit(&decision, || {
        print!("{}", explain_text(&decision, &look.clock))
    });
    Ok(if decision.pick.is_some() { 0 } else { 5 })
}

/// What a live decision is made from: the clock, the readings and the enforcement
/// marks (held-out providers, down marks, burn marks).
struct Look {
    clock: Clock,
    snapshots: Vec<QuotaSnapshot>,
    held: BTreeMap<String, Held>,
    down: BTreeMap<String, Down>,
    burn: BTreeMap<String, BurnMark>,
}

/// Refreshes what is due first; at another time than now, the marks are empty —
/// a dry run of the policy alone. A burn rule is policy, not a mark: its entry
/// condition is read at `at` against the readings as they are now.
fn look(cfg: &Config, at: Option<&str>, offline: bool) -> Result<Look> {
    let snapshots = if offline {
        enforce::refresh_offline(cfg)?
    } else {
        enforce::refresh(cfg)?
    };
    if let Some(text) = at {
        let at_ms = schedule::parse_due(Some(text), None, &jiff::ZonedDateTime::now())?;
        let mut clock = Clock::at(&cfg.arbiter, at_ms)?;
        // The readings are today's; only the schedule is read at `at`.
        clock.reading_now_ms = schedule::now_ms();
        let burn = burning_at(&cfg.arbiter, &snapshots, at_ms);
        return Ok(Look {
            clock,
            snapshots,
            held: BTreeMap::new(),
            down: BTreeMap::new(),
            burn,
        });
    }
    let state = State::load()?;
    Ok(Look {
        clock: Clock::now(&cfg.arbiter)?,
        snapshots,
        held: state.held,
        down: state.down,
        burn: state.burn,
    })
}

/// The burn marks a dry run is made under: every rule whose entry condition
/// holds at `at_ms` against the readings as they are now.
fn burning_at(
    arbiter: &ArbiterConfig,
    snapshots: &[QuotaSnapshot],
    at_ms: i64,
) -> BTreeMap<String, BurnMark> {
    arbiter
        .providers
        .iter()
        .filter_map(|(id, prov)| {
            let rule = prov.burn.as_ref()?;
            let snap = snapshots.iter().find(|s| &s.provider == id)?;
            Some((id.clone(), burn_condition(rule, snap, at_ms)?))
        })
        .collect()
}

/// `arbiter explain` in text: the time and schedule, the order, the pick,
/// then every candidate with its reasons and windows.
pub(crate) fn explain_text(d: &Decision, clock: &Clock) -> String {
    let mut out = String::new();
    let entry = match (&d.schedule, &d.window) {
        (Some(name), Some(window)) => format!("{name} ({window})"),
        (Some(name), None) => name.clone(),
        _ => "none covers this time".to_owned(),
    };
    let _ = writeln!(
        out,
        "{} {}  schedule: {}",
        short_time(&d.local_time),
        d.timezone,
        entry
    );
    let _ = writeln!(out, "order: {}", d.order.join(" → "));
    let _ = writeln!(
        out,
        "pick:  {}",
        d.pick
            .as_ref()
            .map(Pick::model_ref)
            .unwrap_or_else(|| "none".to_owned())
    );
    // In the order tried; providers the entry leaves out come last.
    let mut tried: Vec<&Candidate> = d.candidates.iter().collect();
    tried.sort_by_key(|c| c.rank.unwrap_or(usize::MAX));
    for candidate in tried {
        out.push('\n');
        let _ = write!(out, "{}", candidate_block(candidate, d, clock));
    }
    out
}

/// Where a candidate stands: the one chosen, or how far down the order it
/// is — `None` when it is not a target at all. Burning candidates rank
/// among themselves by urgency, not by the order.
fn standing(c: &Candidate, d: &Decision) -> Option<String> {
    if d.pick.as_ref().is_some_and(|p| p.provider == c.provider) {
        return Some("pick".to_owned());
    }
    if !c.eligible {
        return None;
    }
    if c.burn.is_some() {
        let urgency = burn_urgency(c, &d.burn, d.at_ms);
        let ahead = d
            .candidates
            .iter()
            .filter(|other| {
                if other.provider == c.provider || !other.eligible || other.burn.is_none() {
                    return false;
                }
                // The pick's own order: urgency, then the lower id.
                let theirs = burn_urgency(other, &d.burn, d.at_ms);
                theirs > urgency || (theirs == urgency && other.provider < c.provider)
            })
            .count();
        return Some(format!("{} burn choice", ordinal(ahead + 1)));
    }
    let ahead = d
        .candidates
        .iter()
        .filter(|other| other.eligible && other.rank < c.rank)
        .count();
    Some(format!("{} choice", ordinal(ahead + 1)))
}

/// `1st`, `2nd`, `3rd`, `4th` …
fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) | (0, _) | (4.., _) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        _ => "rd",
    };
    format!("{n}{suffix}")
}

/// One candidate: its verdict, what a switch targets, why, and its windows.
fn candidate_block(c: &Candidate, d: &Decision, clock: &Clock) -> String {
    let mut tags = vec![format!("{:?}", c.health).to_lowercase()];
    tags.extend(standing(c, d));
    if c.held {
        tags.push("held out".to_owned());
    }
    if let Some(window) = &c.burn {
        tags.push(format!("burning {window}"));
    }
    if c.short {
        tags.push("about to run dry".to_owned());
    }
    let mut out = format!("{} — {}\n", c.provider, tags.join(", "));
    if let Some(model) = &c.model {
        let _ = writeln!(out, "  target {}/{}", c.switch_provider, model);
    }
    for reason in &c.reasons {
        let _ = writeln!(out, "  {reason}");
    }
    for window in &c.windows {
        let _ = writeln!(out, "  {}", window_line(window, clock));
        for note in &window.notes {
            let _ = writeln!(out, "    · {note}");
        }
    }
    out
}

/// `daily    62.5% used · 37.5 coins left · max 95.0% · resets in 3h 20m`
fn window_line(w: &WindowView, clock: &Clock) -> String {
    let mut parts = vec![format!("{:<8} {} used", w.name, fmt_pct(w.used_pct))];
    if let Some(left) = w.remaining {
        parts.push(format!(
            "{} left",
            with_unit(left, w.unit.as_deref().unwrap_or(""))
        ));
    }
    if let Some(max) = w.max_pct {
        parts.push(format!("max {}", fmt_pct(max)));
    }
    if let Some(min) = &w.min_remaining {
        parts.push(format!("min {min}"));
    }
    if let Some(ms) = w.resets_at_ms {
        parts.push(format!("resets {}", until(ms, clock)));
    }
    parts.join(" · ")
}

fn with_unit(value: f64, unit: &str) -> String {
    if unit.is_empty() {
        fmt_amount(value)
    } else {
        format!("{} {}", fmt_amount(value), unit)
    }
}

/// When `ms` comes relative to the clock: `now`, `in 25 min`, `in 3h 20m`,
/// or the date and time in the clock's zone when it is more than two days
/// off.
fn until(ms: i64, clock: &Clock) -> String {
    let now = clock.reading_now_ms;
    let minutes = (ms - now) / 60_000;
    match minutes {
        i64::MIN..=0 => "now".to_owned(),
        1..=59 => format!("in {minutes} min"),
        60..=2879 => format!("in {}h {:02}m", minutes / 60, minutes % 60),
        _ => clock.stamp(ms).unwrap_or_default(),
    }
}

/// `2027-01-01T23:05:00+07:00[Asia/Jakarta]` → `2027-01-01 23:05 +07:00`;
/// anything that is not an RFC 9557 timestamp is returned as it is.
fn short_time(iso: &str) -> String {
    let bytes = iso.as_bytes();
    if bytes.len() >= 25
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && let offset = &iso[19..25]
        && (offset.starts_with('+') || offset.starts_with('-'))
    {
        return format!("{} {offset}", iso[..16].replace('T', " "));
    }
    iso.to_owned()
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// `arbiter status` — the pick right now, the defaults patched for new
/// sessions, the sessions the arbiter has moved or is leaving alone, the
/// providers held out, and its latest log lines.
pub(crate) fn cmd_arbiter_status(offline: bool, out: Output) -> Result<()> {
    let cfg = Config::load()?;
    let state = State::load()?;
    let look = look(&cfg, None, offline)?;
    let decision = evaluate_with(
        &cfg.arbiter,
        &look.clock,
        &look.snapshots,
        &state.held,
        &state.down,
        &state.burn,
    );
    let log = enforce::read_log(5);

    out.emit(&status_json(&cfg, &state, &decision, &log), || {
        print!(
            "{}",
            status_text(&cfg, &look.clock, &state, &decision, &log)
        )
    });
    Ok(())
}

fn status_json(
    cfg: &Config,
    state: &State,
    decision: &Decision,
    log: &[(String, String, String, String)],
) -> serde_json::Value {
    let sessions: Vec<serde_json::Value> = state
        .sessions
        .iter()
        .map(|(id, s)| {
            serde_json::json!({
                "id": id,
                "model": s.seen,
                "applied": s.applied,
                "applied_at_ms": s.applied_at_ms,
                "manual_until_ms": s.manual_until_ms,
            })
        })
        .collect();
    serde_json::json!({
        "enabled": cfg.arbiter.enabled,
        "decision": decision,
        "defaults": {
            "agents": cfg.arbiter.agents,
            "patched": state.patched,
            "error": state.patch_error,
            "restore": state.restore,
        },
        "sessions": sessions,
        "held": state.held,
        "down": state.down,
        "burn": state.burn,
        "probe": state.probe,
        "probe_interval_secs": cfg.arbiter.probe_interval_secs,
        "last_tick": state.last,
        "log": log.iter().map(|(time, action, session, detail)| serde_json::json!({
            "time": time,
            "action": action,
            "session": session,
            "detail": detail,
        })).collect::<Vec<_>>(),
    })
}

pub(crate) fn status_text(
    cfg: &Config,
    clock: &Clock,
    state: &State,
    d: &Decision,
    log: &[(String, String, String, String)],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "arbiter: {}  ({})",
        if cfg.arbiter.enabled {
            "enabled"
        } else {
            "disabled"
        },
        d.timezone
    );
    let entry = match (&d.schedule, &d.window) {
        (Some(name), Some(window)) => format!("{name} ({window})"),
        (Some(name), None) => name.clone(),
        _ => "none covers this time".to_owned(),
    };
    let _ = writeln!(
        out,
        "policy:   {}  schedule: {}  pick: {}",
        clock.stamp(d.at_ms).unwrap_or_default(),
        entry,
        d.pick
            .as_ref()
            .map(Pick::model_ref)
            .unwrap_or_else(|| "none".to_owned())
    );
    for candidate in &d.candidates {
        let line = format!(
            "  {:<16} {:<8}",
            candidate.provider,
            format!("{:?}", candidate.health).to_lowercase()
        );
        let mut notes: Vec<String> = Vec::new();
        notes.extend(standing(candidate, d));
        if candidate.held {
            notes.push("held out".to_owned());
        }
        if let Some(window) = &candidate.burn {
            notes.push(format!("burning {window}"));
        }
        if candidate.short {
            notes.push("about to run dry".to_owned());
        }
        notes.extend(candidate.reasons.iter().cloned());
        let _ = writeln!(out, "{line} {}", notes.join(" · "));
    }

    let _ = write!(out, "defaults: ");
    match (&state.patched, &state.patch_error) {
        (Some(patched), _) => {
            let models: Vec<String> = patched
                .models
                .iter()
                .map(|(agent, model)| {
                    // The arbiter moves agents between providers, not
                    // between a provider's models: what it left alone is
                    // the user's choice there.
                    let kept = model != &patched.pick;
                    if kept {
                        format!("{agent} → {model} (its own)")
                    } else {
                        format!("{agent} → {model}")
                    }
                })
                .collect();
            let _ = writeln!(
                out,
                "{}  (patched {})",
                models.join(", "),
                clock.stamp(patched.at_ms).unwrap_or_default()
            );
        }
        (None, Some(failed)) => {
            let _ = writeln!(
                out,
                "{} → {}  (patching failed: {})",
                cfg.arbiter.agents.join(", "),
                failed.model,
                failed.error
            );
        }
        (None, None) => {
            out.push_str(&format!(
                "{} — not patched\n",
                cfg.arbiter.agents.join(", ")
            ));
        }
    }
    if !state.restore.is_empty() {
        let back: Vec<String> = state
            .restore
            .iter()
            .map(|(agent, model)| match model {
                Some(model) => format!("{agent} → {model}"),
                None => format!("{agent} → OpenCode's default"),
            })
            .collect();
        let _ = writeln!(
            out,
            "  reset --restore-config puts back: {}",
            back.join(", ")
        );
    }

    if state.held.is_empty() {
        out.push_str("held out: none\n");
    } else {
        out.push_str("held out:\n");
        for (provider, held) in &state.held {
            let windows: Vec<&str> = held.windows.iter().map(|w| w.name.as_str()).collect();
            let _ = writeln!(
                out,
                "  {provider}  since {}  ({})",
                clock.stamp(held.since_ms).unwrap_or_default(),
                windows.join(", ")
            );
        }
    }

    if state.burn.is_empty() {
        out.push_str("burn: none\n");
    } else {
        out.push_str("burn:\n");
        for (provider, mark) in &state.burn {
            let _ = writeln!(
                out,
                "  {provider}  {} window, resets {}  (since {})",
                mark.window,
                clock.stamp(mark.reset_at_ms).unwrap_or_default(),
                clock.stamp(mark.entered_at_ms).unwrap_or_default()
            );
        }
    }

    if state.down.is_empty() {
        out.push_str("down: none\n");
    } else {
        out.push_str("down:\n");
        for (provider, d) in &state.down {
            let _ = writeln!(
                out,
                "  {provider}  until {}  {}",
                down_until_text(d.until_ms, clock),
                d.reason
            );
        }
    }

    if cfg.arbiter.probe_interval_secs == 0 {
        out.push_str("probe: off\n");
    } else if state.probe.is_empty() {
        out.push_str("probe: none\n");
    } else {
        let _ = writeln!(out, "probe (every {}s):", cfg.arbiter.probe_interval_secs);
        for (provider, r) in &state.probe {
            let word = if r.ok {
                "ok".to_owned()
            } else {
                format!("fail ({})", r.detail)
            };
            let _ = writeln!(
                out,
                "  {provider}  last probe {}  {word}",
                clock.stamp(r.last_at_ms).unwrap_or_default()
            );
        }
    }

    if state.sessions.is_empty() {
        out.push_str("sessions: none tracked\n");
    } else {
        out.push_str("sessions:\n");
        for (id, s) in &state.sessions {
            let _ = writeln!(out, "  {}", session_line(id, s, clock));
        }
    }

    if log.is_empty() {
        out.push_str("recent: nothing logged yet\n");
    } else {
        let _ = writeln!(out, "recent (last {}):", log.len());
        for (time, action, session, detail) in log {
            let _ = writeln!(out, "  {time}  {action:<8} {session}  {detail}");
        }
    }
    out
}

/// What the arbiter remembers about one session, on one line.
fn session_line(id: &str, s: &enforce::SessionState, clock: &Clock) -> String {
    let mut line = format!("{id}  {}", s.seen.as_deref().unwrap_or("?"));
    match (&s.applied, s.applied_at_ms) {
        // Still on the model it was switched to.
        (Some(applied), Some(at)) if s.seen.as_deref() == Some(applied) => {
            let _ = write!(
                line,
                "  (switched here {})",
                clock.stamp(at).unwrap_or_default()
            );
        }
        // Due to move, but has not yet: manual override, minimum stay, or
        // a failed switch.
        _ => {}
    }
    if let Some(until) = s.manual_until_ms.filter(|until| *until > clock.at_ms) {
        let _ = write!(
            line,
            "  (manual until {})",
            clock.stamp(until).unwrap_or_default()
        );
    }
    if let Some(e) = &s.error {
        let _ = write!(line, "  (switch failed: {})", e.error);
    }
    line
}

// ---------------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------------

/// `arbiter reset [SESSION] [--restore-config]` — forget what the arbiter
/// remembers: one session's history, or everything.
pub(crate) fn cmd_arbiter_reset(
    session: Option<&str>,
    restore_config: bool,
    out: Output,
) -> Result<()> {
    let cfg = Config::load()?;
    let report = enforce::reset(&cfg, session, restore_config)?;
    out.emit(
        &serde_json::json!({
            "sessions_cleared": report.sessions_cleared,
            "restored": report.restored,
            "put_back": report.put_back,
        }),
        || {
            match session {
                Some(id) if report.sessions_cleared == 0 => {
                    println!("arbiter: nothing remembered for session {id}")
                }
                Some(id) => println!("arbiter: forgot session {id}"),
                None => println!(
                    "arbiter: forgot {} sessions' history",
                    report.sessions_cleared
                ),
            }
            if report.restored {
                let agents: Vec<&str> = report.put_back.keys().map(String::as_str).collect();
                println!(
                    "arbiter: {} back to what they were before the arbiter patched them",
                    agents.join(", ")
                );
            } else if restore_config && cfg.arbiter.agents.is_empty() {
                println!("arbiter: nothing to restore — `agents` is empty");
            } else if restore_config {
                println!("arbiter: nothing to restore — no agent default was replaced");
            }
        },
    );
    Ok(())
}

/// `arbiter fail PROVIDER [--minutes N] [--reason TEXT] [--clear]` — take a
/// provider out (or put it back) when its calls fail, before any usage
/// endpoint can say so.
pub(crate) fn cmd_arbiter_fail(
    provider: &str,
    minutes: Option<i64>,
    probe_hold: bool,
    reason: Option<&str>,
    clear: bool,
    out: Output,
) -> Result<()> {
    let cfg = Config::load()?;
    if probe_hold && cfg.arbiter.probe_interval_secs == 0 {
        return Err(Error::InvalidInput {
            msg: "probes are off — set [arbiter] probe_interval_secs first".into(),
        }
        .into());
    }
    let report = enforce::mark_down(
        &cfg,
        provider,
        minutes,
        probe_hold,
        reason.map(str::to_owned),
        clear,
    )?;
    out.emit(
        &serde_json::json!({
            "provider": report.provider,
            "down": report.down,
            "until_ms": report.until_ms,
            "probe": probe_hold,
            "cleared": report.cleared,
        }),
        || {
            if clear && !report.cleared {
                println!("arbiter: {provider} was not marked down");
            } else if clear {
                println!("arbiter: {provider} is back in");
            } else if probe_hold {
                println!(
                    "arbiter: {provider} is out until a probe passes (testing every {}s — `arbiter fail {provider} --clear` brings it back by hand)",
                    cfg.arbiter.probe_interval_secs
                );
            } else {
                let clock = Clock::now(&cfg.arbiter).ok();
                let until = report
                    .until_ms
                    .and_then(|ms| clock.as_ref().map(|c| down_until_text(ms, c)))
                    .unwrap_or_else(|| "now".into());
                println!("arbiter: {provider} is out until {until}");
            }
        },
    );
    Ok(())
}

/// `arbiter probe PROVIDER` — one minimal request to a provider, now: the
/// request the daemon repeats while a provider is held, to see whether it
/// is back. Exit code 0 when it answers, 4 when it does not.
pub(crate) fn cmd_arbiter_probe(provider: &str, out: Output) -> Result<i32> {
    let cfg = Config::load()?;
    if !cfg.arbiter.providers.contains_key(provider) {
        return Err(Error::InvalidInput {
            msg: format!("no [arbiter.providers.{provider}] entry"),
        }
        .into());
    }
    let outcome = probe::probe(&cfg, provider, true);
    out.emit(
        &serde_json::json!({
            "provider": provider,
            "ok": outcome.ok,
            "detail": outcome.detail,
        }),
        || {
            let word = if outcome.ok { "ok" } else { "fail" };
            println!("arbiter: probe {provider} — {word} ({})", outcome.detail);
        },
    );
    Ok(if outcome.ok { 0 } else { 4 })
}

/// `arbiter switch [--to MODEL] [--session ID] [--reason TEXT]` — move one
/// session to another allowlisted model, or to the arbiter's current pick.
pub(crate) fn cmd_arbiter_switch(
    to: Option<&str>,
    session: Option<&str>,
    reason: Option<&str>,
    out: Output,
) -> Result<()> {
    let cfg = Config::load()?;
    let report = enforce::switch_to(&cfg, to, session, reason)?;
    out.emit(
        &serde_json::json!({
            "session": report.session,
            "from": report.from,
            "to": report.to,
            "moved": report.moved,
            "detail": report.detail,
        }),
        || {
            if report.moved {
                println!(
                    "arbiter: {} moved from {} to {} ({})",
                    report.session, report.from, report.to, report.detail
                );
            } else {
                println!(
                    "arbiter: {} already runs {} — nothing to do",
                    report.session, report.to
                );
            }
        },
    );
    Ok(())
}

const PLUGIN_SOURCE: &str = include_str!("../plugin/mdrv-oc-arbiter.mjs");
const PLUGIN_FILE: &str = "mdrv-oc-arbiter.mjs";

/// `arbiter plugin [--dir DIR] [--force]` — install the failover plugin
/// into OpenCode's plugin directory. It reports provider failures into
/// mdrv-oc's breaker inbox and moves a failing session to the pick.
pub(crate) fn cmd_arbiter_plugin(
    dir: Option<&std::path::Path>,
    force: bool,
    out: Output,
) -> Result<()> {
    let target_dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => plugin_dir()?,
    };
    let target = target_dir.join(PLUGIN_FILE);
    if target.exists() && !force {
        return Err(Error::InvalidInput {
            msg: format!("{} exists — pass --force to overwrite it", target.display()),
        }
        .into());
    }
    std::fs::create_dir_all(&target_dir)?;
    std::fs::write(&target, PLUGIN_SOURCE)?;
    out.emit(
        &serde_json::json!({ "path": target.display().to_string() }),
        || {
            println!("arbiter: installed {}", target.display());
            println!(
                "OpenCode picks plugins up on reload — restart the server or run /reload if it does not."
            );
        },
    );
    Ok(())
}

/// Where OpenCode keeps single-file plugins: `plugins/` next to whatever
/// config file it would load ($OPENCODE_CONFIG, else the XDG config dir).
fn plugin_dir() -> Result<std::path::PathBuf> {
    if let Some(path) = mdrv_oc::quota::credential::opencode_config_path()
        && let Some(parent) = path.parent()
    {
        return Ok(parent.join("plugins"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Ok(std::path::PathBuf::from(dir)
            .join("opencode")
            .join("plugins"));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| Error::InvalidInput {
        msg: "no HOME and no OpenCode config found — pass --dir".into(),
    })?;
    Ok(std::path::PathBuf::from(home)
        .join(".config")
        .join("opencode")
        .join("plugins"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdrv_oc::config::Weekday;
    use mdrv_oc::quota::arbiter::{Health, WindowView};
    use pretty_assertions::assert_eq;

    const NOW: i64 = 1_798_819_200_000; // 2027-01-01 23:00 WIB

    fn window(name: &str, pct: f64, remaining: Option<f64>) -> WindowView {
        WindowView {
            name: name.into(),
            used_pct: pct,
            used: None,
            limit: None,
            remaining,
            unit: remaining.as_ref().map(|_| "coins".to_owned()),
            resets_at_ms: Some(NOW + 200 * 60_000),
            max_pct: Some(95.0),
            min_remaining: None,
            ok: true,
            notes: Vec::new(),
        }
    }

    fn decision() -> Decision {
        Decision {
            at_ms: NOW,
            local_time: "2027-01-01T23:00:00+07:00[Asia/Jakarta]".into(),
            timezone: "Asia/Jakarta".into(),
            schedule: Some("night".into()),
            window: Some("mon–fri 23:00–24:00".into()),
            order: vec![
                "zaleris".into(),
                "zai-coding-plan".into(),
                "openkodo".into(),
            ],
            pick: Some(Pick {
                provider: "zaleris".into(),
                switch_provider: "zaleris".into(),
                model: "deepseek-v4.1-flash-1214".into(),
                burn: None,
            }),
            burn: BTreeMap::new(),
            candidates: vec![
                Candidate {
                    provider: "openkodo".into(),
                    switch_provider: "openkodo".into(),
                    model: Some("deepseek-v4.1-flash-1214".into()),
                    health: Health::Ok,
                    short: false,
                    held: false,
                    burn: None,
                    eligible: true,
                    rank: Some(2),
                    reasons: Vec::new(),
                    windows: vec![window("5h", 10.0, None)],
                },
                Candidate {
                    provider: "zai-coding-plan".into(),
                    switch_provider: "zai-coding-sleev".into(),
                    model: Some("glm-5.3-flash".into()),
                    health: Health::Spent,
                    short: false,
                    held: true,
                    burn: None,
                    eligible: false,
                    rank: Some(1),
                    reasons: vec!["held out since 2027-01-01 22:41: it crossed a limit".into()],
                    windows: vec![window("5h", 96.0, None)],
                },
                Candidate {
                    provider: "zaleris".into(),
                    switch_provider: "zaleris".into(),
                    model: Some("deepseek-v4.1-flash-1214".into()),
                    health: Health::Ok,
                    short: false,
                    held: false,
                    burn: None,
                    eligible: true,
                    rank: Some(0),
                    reasons: Vec::new(),
                    windows: vec![window("daily", 62.5, Some(37.5))],
                },
            ],
        }
    }

    #[test]
    fn explain_lists_the_order_then_every_candidate() {
        let clock = Clock::manual(NOW, 23 * 60, Weekday::Fri);
        let text = explain_text(&decision(), &clock);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[..3],
            [
                "2027-01-01 23:00 +07:00 Asia/Jakarta  schedule: night (mon–fri 23:00–24:00)",
                "order: zaleris → zai-coding-plan → openkodo",
                "pick:  zaleris/deepseek-v4.1-flash-1214",
            ]
        );
        // In the order tried, not alphabetical; only the chosen one is the
        // pick, the next eligible one says how far down it is.
        let zaleris = text.find("zaleris — ok, pick").unwrap();
        let zai = text.find("zai-coding-plan — spent, held out").unwrap();
        let openkodo = text.find("openkodo — ok, 2nd choice").unwrap();
        assert!(zaleris < zai && zai < openkodo, "{text}");
        assert!(text.contains("  target zai-coding-sleev/glm-5.3-flash\n"));
        assert!(text.contains("  held out since 2027-01-01 22:41"));
        assert!(
            text.contains("  daily    62.5% used · 37.5 coins left · max 95.0% · resets in 3h 20m")
        );
        assert!(text.contains("  5h       96.0% used · max 95.0% · resets in 3h 20m"));
    }

    #[test]
    fn short_time_keeps_what_it_does_not_know() {
        assert_eq!(
            short_time("2027-01-01T23:00:00+07:00[Asia/Jakarta]"),
            "2027-01-01 23:00 +07:00"
        );
        assert_eq!(short_time(""), "");
        assert_eq!(short_time("2027-01-01 23:00"), "2027-01-01 23:00");
    }

    #[test]
    fn until_scales_with_the_distance() {
        let clock = Clock::manual(NOW, 23 * 60, Weekday::Fri);
        assert_eq!(until(NOW, &clock), "now");
        assert_eq!(until(NOW - 5_000, &clock), "now");
        assert_eq!(until(NOW + 25 * 60_000, &clock), "in 25 min");
        assert_eq!(until(NOW + 200 * 60_000, &clock), "in 3h 20m");
        // Three days out: the date and time, in the clock's (UTC) zone.
        assert_eq!(until(NOW + 3 * 86_400_000, &clock), "2027-01-04 16:00");
        // A dry run reads the schedule at `at_ms`, the readings at the
        // real now.
        let mut dry = Clock::manual(NOW + 3_600_000, 0, Weekday::Sat);
        dry.reading_now_ms = NOW;
        assert_eq!(until(NOW + 25 * 60_000, &dry), "in 25 min");
    }

    #[test]
    fn ordinals_take_the_right_suffix() {
        assert_eq!(ordinal(1), "1st");
        assert_eq!(ordinal(2), "2nd");
        assert_eq!(ordinal(3), "3rd");
        assert_eq!(ordinal(4), "4th");
        assert_eq!(ordinal(11), "11th");
        assert_eq!(ordinal(12), "12th");
        assert_eq!(ordinal(13), "13th");
        assert_eq!(ordinal(21), "21st");
        assert_eq!(ordinal(111), "111th");
    }

    #[test]
    fn status_names_the_pick_defaults_and_manual_sessions() {
        // Disabled, so no providers have to be configured; the status is
        // the same either way.
        let cfg = Config::parse(
            "[arbiter]\nenabled = false\ntimezone = \"Asia/Jakarta\"\n",
            std::path::Path::new("/nowhere/config.toml"),
        )
        .unwrap();
        let clock = Clock::at(&cfg.arbiter, NOW).unwrap();
        let mut state = State {
            patched: Some(enforce::Patched {
                pick: "zaleris/deepseek-v4.1-flash-1214".into(),
                models: BTreeMap::from([
                    // The arbiter left build's own model on its provider.
                    ("build".into(), "zai-coding-sleev/glm-5.4".into()),
                    ("plan".into(), "zaleris/deepseek-v4.1-flash-1214".into()),
                ]),
                at_ms: NOW - 60_000,
            }),
            ..Default::default()
        };
        state.sessions.insert(
            "ses_1".into(),
            enforce::SessionState {
                seen: Some("routerplus/deepseek-v4.1-flash-1214".into()),
                seen_since_ms: NOW,
                manual_until_ms: Some(NOW + 1_800_000),
                ..Default::default()
            },
        );
        let log = vec![(
            "2027-01-01 22:58".to_owned(),
            "manual".to_owned(),
            "ses_1".to_owned(),
            "a → b".to_owned(),
        )];
        let text = status_text(&cfg, &clock, &state, &decision(), &log);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "arbiter: disabled  (Asia/Jakarta)");
        assert_eq!(
            lines[1],
            "policy:   2027-01-01 23:00  schedule: night (mon–fri 23:00–24:00)  pick: \
             zaleris/deepseek-v4.1-flash-1214"
        );
        assert_eq!(lines[2], "  openkodo         ok       2nd choice");
        assert_eq!(
            lines[3],
            "  zai-coding-plan  spent    held out · held out since 2027-01-01 22:41: it crossed a \
             limit"
        );
        assert_eq!(lines[4], "  zaleris          ok       pick");
        assert_eq!(
            lines[5],
            "defaults: build → zai-coding-sleev/glm-5.4 (its own), plan → \
             zaleris/deepseek-v4.1-flash-1214  (patched 2027-01-01 22:59)"
        );
        assert_eq!(lines[6], "held out: none");
        assert_eq!(lines[7], "burn: none");
        assert_eq!(lines[8], "down: none");
        assert_eq!(lines[9], "probe: off");
        assert_eq!(lines[10], "sessions:");
        assert_eq!(
            lines[11],
            "  ses_1  routerplus/deepseek-v4.1-flash-1214  (manual until 2027-01-01 23:30)"
        );
        assert_eq!(lines[12], "recent (last 1):");
        assert_eq!(lines[13], "  2027-01-01 22:58  manual   ses_1  a → b");
        assert_eq!(lines.len(), 14);
    }

    #[test]
    fn status_names_the_probes_and_when_they_are_off() {
        let mk = |interval: u64| {
            Config::parse(
                &format!(
                    "[arbiter]\nenabled = false\ntimezone = \"Asia/Jakarta\"\nprobe_interval_secs = {interval}\n"
                ),
                std::path::Path::new("/nowhere/config.toml"),
            )
            .unwrap()
        };
        let clock = Clock::at(&mk(300).arbiter, NOW).unwrap();
        let d = decision();
        let log: Vec<(String, String, String, String)> = Vec::new();
        let mut state = State::default();
        state.probe.insert(
            "zaleris".to_owned(),
            probe::ProbeRecord {
                last_at_ms: NOW,
                ok: false,
                detail: "429".into(),
            },
        );
        // Probing on: the section names the last request.
        let text = status_text(&mk(300), &clock, &state, &d, &log);
        assert!(text.contains("probe (every 300s):"), "{text}");
        assert!(
            text.contains("  zaleris  last probe 2027-01-01 23:00  fail (429)"),
            "{text}"
        );
        // Probing off: one quiet line.
        let text = status_text(&mk(0), &clock, &state, &d, &log);
        assert!(text.contains("probe: off"), "{text}");
        assert!(!text.contains("fail (429)"), "{text}");
    }

    #[test]
    fn status_shows_what_a_restore_puts_back() {
        let cfg = Config::parse(
            "[arbiter]\nenabled = false\ntimezone = \"Asia/Jakarta\"\n",
            std::path::Path::new("/nowhere/config.toml"),
        )
        .unwrap();
        let clock = Clock::at(&cfg.arbiter, NOW).unwrap();
        let mut state = State::default();
        state
            .restore
            .insert("build".into(), Some("zai-coding-sleev/glm-5.4".into()));
        state.restore.insert("plan".into(), None);
        let text = status_text(&cfg, &clock, &state, &decision(), &[]);
        let back = "  reset --restore-config puts back: build → zai-coding-sleev/glm-5.4, plan → \
                    OpenCode's default";
        assert!(
            text.lines().any(|line| line == back),
            "no {back:?} in:\n{text}"
        );
        let after = text.lines().position(|line| line == back).unwrap() + 1;
        assert_eq!(text.lines().nth(after), Some("held out: none"));
    }

    #[test]
    fn status_and_explain_name_what_is_burning() {
        let cfg = Config::parse(
            "[arbiter]\nenabled = false\ntimezone = \"Asia/Jakarta\"\n",
            std::path::Path::new("/nowhere/config.toml"),
        )
        .unwrap();
        let clock = Clock::at(&cfg.arbiter, NOW).unwrap();
        let mut state = State::default();
        state.burn.insert(
            "zaleris".into(),
            BurnMark {
                window: "daily".into(),
                reset_at_ms: NOW + 6 * 3_600_000,
                entered_at_ms: NOW - 60_000,
            },
        );
        let mut d = decision();
        d.candidates[0].burn = Some("5h".into());
        d.candidates[2].burn = Some("daily".into());
        d.burn = state.burn.clone();
        d.burn.insert(
            "openkodo".into(),
            BurnMark {
                window: "5h".into(),
                reset_at_ms: NOW + 48 * 3_600_000,
                entered_at_ms: NOW,
            },
        );
        // 37.5% over six hours burns before 90% over two days.
        let text = status_text(&cfg, &clock, &state, &d, &[]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[2],
            "  openkodo         ok       2nd burn choice · burning 5h"
        );
        assert_eq!(lines[4], "  zaleris          ok       pick · burning daily");
        assert_eq!(lines[7], "burn:");
        assert_eq!(
            lines[8],
            "  zaleris  daily window, resets 2027-01-02 05:00  (since 2027-01-01 22:59)"
        );
        assert_eq!(lines[9], "down: none");

        let text = explain_text(&d, &clock);
        assert!(text.contains("zaleris — ok, pick, burning daily"), "{text}");
        assert!(
            text.contains("openkodo — ok, 2nd burn choice, burning 5h"),
            "{text}"
        );
    }

    #[test]
    fn a_dry_run_reads_the_burn_rules_at_that_time() {
        use mdrv_oc::quota::snapshot::{Level, QuotaSnapshot, WindowStat};

        let cfg = Config::parse(
            "[arbiter]\ntimezone = \"Asia/Jakarta\"\n\n[arbiter.providers.zaleris.burn]\nwindow = \
             \"daily\"\nhours = 12\nused_max_pct = 80\n",
            std::path::Path::new("/nowhere/config.toml"),
        )
        .unwrap();
        let mut snap = QuotaSnapshot::empty("zaleris", "zaleris");
        snap.fetched_at_ms = Some(NOW - 60_000);
        snap.stale = false;
        snap.windows.push(WindowStat {
            name: "daily".into(),
            used_pct: 30.0,
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            resets_at_ms: Some(NOW + 8 * 3_600_000),
            primary: true,
            display: false,
            level: Level::Ok,
        });
        snap.level = Level::Ok;
        let snaps = [snap];
        // Eight hours before the reset: within the rule's twelve.
        let burn = burning_at(&cfg.arbiter, &snaps, NOW);
        assert_eq!(burn["zaleris"].window, "daily");
        assert_eq!(burn["zaleris"].entered_at_ms, NOW);
        // Read thirteen hours before it: not yet. Over the threshold: not
        // at all.
        assert!(burning_at(&cfg.arbiter, &snaps, NOW - 5 * 3_600_000).is_empty());
        let mut over = snaps.clone();
        over[0].windows[0].used_pct = 80.0;
        assert!(burning_at(&cfg.arbiter, &over, NOW).is_empty());
    }

    #[test]
    fn plugin_install_writes_the_bundled_file_and_refuses_to_clobber() {
        let dir = std::env::temp_dir().join(format!(
            "mdrv-oc-arbiter-plugin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let plugin = dir.join(PLUGIN_FILE);

        // First install writes the bundled source.
        cmd_arbiter_plugin(Some(&dir), false, Output::Human).unwrap();
        let text = std::fs::read_to_string(&plugin).unwrap();
        assert!(text.contains("register(ctx?.session, \"retry\""));
        assert!(text.contains("export default { id: PLUGIN_ID, setup }"));

        // A second install needs --force.
        assert!(cmd_arbiter_plugin(Some(&dir), false, Output::Human).is_err());
        cmd_arbiter_plugin(Some(&dir), true, Output::Human).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
