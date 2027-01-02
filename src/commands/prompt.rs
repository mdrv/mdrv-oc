// ===========================================================================
// prompt.rs — `session prompt` (send / schedule / list / cancel), `session
// list --server`, and the `daemon` that delivers scheduled prompts.
//
// This absorbs `opencode-prompt` + `opencode-sessions` from the old Nushell
// config, plus the scheduler on top. Delivery goes through the OpenCode
// background service's HTTP API (see `oc::server`); scheduled jobs live in
// the locked JSON queue (see `oc::schedule`).
//
// Daemon loop, per ~20 s tick:
//   1. lock queue → load → mark every due job `delivering` (attempts +1 on
//      retries) → save → unlock;
//   2. POST each outside the lock (switch agent/model first when asked);
//      success → `delivered`, failure → back to `pending` (or `failed` once
//      MAX_ATTEMPTS is reached, keeping the last error);
//   3. lock → save final states → unlock.
// A crash between (1) and (3) is recovered on the next load: `delivering`
// normalizes to `pending`, and the rare redelivered prompt beats a silently
// dropped one.
// ===========================================================================

use crate::commands::util::{Output, prompt_line};
use anyhow::{Context, Result, bail};
use mdrv_oc as oc;
use mdrv_oc::config::Config;
use mdrv_oc::quota::arbiter;
use mdrv_oc::quota::guard;
use mdrv_oc::schedule::{self, Job, JobState, ModelRef, Queue};
use mdrv_oc::server::{self, Endpoint, ServerSession};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::time::Duration;

/// Everything `session prompt` needs for the send-or-schedule path.
pub(crate) struct PromptArgs {
    pub text: Vec<String>,
    pub file: Option<std::path::PathBuf>,
    pub session: Option<String>,
    pub new: bool,
    pub dir: Option<std::path::PathBuf>,
    pub title: Option<String>,
    pub at: Option<String>,
    pub in_: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub url: Option<String>,
}

/// `mdrv-oc session prompt [TEXT] ...` — deliver now, or queue for the daemon.
pub(crate) fn cmd_session_prompt(args: PromptArgs) -> Result<()> {
    let text = resolve_text(&args.text, args.file.as_deref())?;

    // Parse `--at`/`--in` before anything else so a typo fails fast.
    let due_ms = if args.at.is_some() || args.in_.is_some() {
        Some(schedule::parse_due(
            args.at.as_deref(),
            args.in_.as_deref(),
            &jiff::ZonedDateTime::now(),
        )?)
    } else {
        None
    };

    // `--new` never talks to the server: delivery spawns `opencode run` in
    // the target directory, so scheduling works while the server is down too.
    if args.new {
        let dir = new_dir(&args)?;
        if let Some(m) = &args.model {
            parse_model(m)?; // fail on a malformed model now, not at delivery
        }
        if let Some(due_ms) = due_ms {
            schedule_new_job(&dir, args.title, &text, due_ms, args.agent, args.model)?;
        } else {
            deliver_new_now(&dir, args.title, args.agent, args.model, &text)?;
        }
        return Ok(());
    }

    let ep = server::resolve_endpoint(args.url.as_deref())
        .context("locating the OpenCode server for prompt delivery")?;

    let target = resolve_target(&ep, args.session.as_deref())?;

    if let Some(due_ms) = due_ms {
        schedule_job(&target, &text, due_ms, args.agent, args.model)?;
    } else {
        deliver_now(&ep, target, &text, args.agent, args.model)?;
    }
    Ok(())
}

/// Prompt text source: joined positional args (single `-` = stdin), else
/// `--file` (`-` = stdin). Requiring one explicit source beats silently
/// reading an empty stdin.
fn resolve_text(words: &[String], file: Option<&std::path::Path>) -> Result<String> {
    let text = if !words.is_empty() {
        if words.len() == 1 && words[0] == "-" {
            read_stdin()?
        } else {
            words.join(" ")
        }
    } else if let Some(path) = file {
        if path.as_os_str() == "-" {
            read_stdin()?
        } else {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
    } else {
        bail!("no prompt text given: pass TEXT, --file <PATH>, or \"-\" for stdin")
    };
    if text.trim().is_empty() {
        bail!("prompt text is empty");
    }
    Ok(text)
}

fn read_stdin() -> Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("reading prompt text from stdin")?;
    Ok(buf)
}

/// The session to prompt: `--session` (exact id, then unique prefix across
/// all projects), else the interactive picker.
fn resolve_target(ep: &Endpoint, session: Option<&str>) -> Result<ServerSession> {
    match session {
        Some(sel) => {
            let all = server::sessions(ep, 1000)?;
            if let [one] = all.iter().filter(|s| s.id == sel).collect::<Vec<_>>()[..] {
                return Ok(one.clone());
            }
            let prefix: Vec<_> = all.iter().filter(|s| s.id.starts_with(sel)).collect();
            match prefix.len() {
                1 => Ok(prefix[0].clone()),
                0 => bail!(
                    "no server session matches {sel:?} ({} session(s) known to the server)",
                    all.len()
                ),
                n => bail!(
                    "{sel:?} matched {n} sessions; use a longer prefix:\n{}",
                    prefix
                        .iter()
                        .take(8)
                        .map(|s| format!("  • {}", display_id_title(s)))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            }
        }
        None => pick_session(ep),
    }
}

fn display_id_title(s: &ServerSession) -> String {
    let title = s.title.as_deref().unwrap_or("(untitled)");
    format!(
        "{}  {}  [{}]",
        s.id,
        title,
        s.directory.as_deref().unwrap_or("?")
    )
}

/// Interactive numbered picker over the server's sessions — same style as the
/// import picker (numbered list + stdin line).
fn pick_session(ep: &Endpoint) -> Result<ServerSession> {
    if !std::io::stdin().is_terminal() {
        bail!("no --session given and stdin is not a terminal: pass --session <ID>")
    }
    let all = server::sessions(ep, 1000)?;
    if all.is_empty() {
        bail!("the OpenCode server reports no sessions");
    }
    println!("sessions (newest first per project):");
    for (i, s) in all.iter().take(50).enumerate() {
        println!("  {:>3})  {}", i + 1, display_id_title(s));
    }
    if all.len() > 50 {
        println!(
            "  ... {} more (pass --session <ID> directly)",
            all.len() - 50
        );
    }
    let Some(line) = prompt_line("session number (or empty to cancel)? ")? else {
        bail!("cancelled");
    };
    let n: usize = line.trim().parse().context("not a number")?;
    if n == 0 || n > all.len().min(50) {
        bail!("cancelled");
    }
    Ok(all[n - 1].clone())
}

/// Immediate delivery: optional agent/model switch, then POST the prompt.
fn deliver_now(
    ep: &Endpoint,
    target: ServerSession,
    text: &str,
    agent: Option<String>,
    model: Option<String>,
) -> Result<()> {
    apply_switches(ep, &target.id, agent, model)?;
    server::prompt(ep, &target.id, text)?;
    println!(
        "✓ sent to {} ({})",
        target.title.as_deref().unwrap_or("(untitled)"),
        target.id
    );
    Ok(())
}

fn apply_switches(
    ep: &Endpoint,
    session_id: &str,
    agent: Option<String>,
    model: Option<String>,
) -> Result<()> {
    if let Some(agent) = agent {
        server::switch_agent(ep, session_id, &agent)
            .with_context(|| format!("switching agent to {agent:?}"))?;
    }
    if let Some(model) = model {
        let (provider, id) = parse_model(&model)?;
        server::switch_model(ep, session_id, &provider, &id)
            .with_context(|| format!("switching model to {model:?}"))?;
    }
    Ok(())
}

fn parse_model(s: &str) -> Result<(String, String)> {
    let (provider, id) = s.split_once('/').ok_or_else(|| {
        anyhow::anyhow!("--model expects PROVIDER/ID, e.g. zai-coding-plan/glm-5.3-flash")
    })?;
    if provider.is_empty() || id.is_empty() {
        anyhow::bail!("--model expects PROVIDER/ID, e.g. zai-coding-plan/glm-5.3-flash");
    }
    Ok((provider.to_owned(), id.to_owned()))
}

/// Queue the job, warn when no daemon is watching, and confirm.
/// A due time already gone is legal: the daemon fires it once, immediately.
fn warn_if_past(due_ms: i64) {
    if due_ms < schedule::now_ms() {
        eprintln!("⚠ that time has passed — the prompt fires on the next daemon tick, late");
    }
}

fn schedule_job(
    target: &ServerSession,
    text: &str,
    due_ms: i64,
    agent: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let model = model
        .map(|m| parse_model(&m))
        .transpose()?
        .map(|(provider, id)| ModelRef { provider, id });

    let mut job = Job {
        id: String::new(),
        created_ms: schedule::now_ms(),
        due_ms,
        session_id: target.id.clone(),
        session_title: target.title.clone(),
        new_dir: None,
        text: text.to_owned(),
        agent,
        model,
        state: JobState::Pending,
        attempts: 0,
        last_attempt_ms: None,
        last_error: None,
        held_ms: None,
        held_reason: None,
        done_ms: None,
    };

    let job_id = Queue::with_locked(|q| {
        job.id = q.new_job_id();
        q.jobs.push(job.clone());
        Ok(job.id.clone())
    })?;

    warn_if_past(due_ms);
    quota_hint(&job);
    if !schedule::daemon_running() {
        eprintln!(
            "⚠ no mdrv-oc daemon is running — the prompt will wait until you start one:\n  mdrv-oc daemon"
        );
    }
    println!(
        "⏱ scheduled {} → {} ({}) due {}",
        job_id,
        target.title.as_deref().unwrap_or("(untitled)"),
        target.id,
        schedule::format_ms(due_ms)
    );
    Ok(())
}

/// A schedule-time note when the target provider's stored reading is
/// already warn or stop: the job may be held or delivered into a window
/// that runs out mid-run. Reads the local store only — scheduling never
/// touches the network, and a stale reading is still worth knowing about.
fn quota_hint(job: &Job) {
    let Some(model) = &job.model else {
        return;
    };
    let Ok(store) = oc::quota::snapshot::Store::load() else {
        return;
    };
    let Some(snap) = store.providers.get(&model.provider) else {
        return;
    };
    let level = match snap.level {
        oc::quota::snapshot::Level::Warn => "warn",
        oc::quota::snapshot::Level::Stop => "stop",
        _ => return,
    };
    let pct = snap
        .pct()
        .map(oc::quota::format::fmt_pct)
        .unwrap_or_else(|| "unknown".to_owned());
    eprintln!(
        "⚠ {} ({}) quota is at {level} ({pct}) — the job may be held or cut short",
        snap.label, model.provider
    );
}

/// `--dir` for `--new`, canonicalized and validated when the prompt is
/// scheduled, so a typo fails now rather than at delivery time.
fn new_dir(args: &PromptArgs) -> Result<String> {
    let input = args.dir.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--new needs --dir <DIR>: where should the new session live?")
    })?;
    let dir = oc::pathutil::normalize_directory(&input.to_string_lossy())?;
    if !dir.is_dir() {
        anyhow::bail!("--dir {}: no such directory", dir.display());
    }
    Ok(dir.to_string_lossy().into_owned())
}

/// The `opencode` binary to drive for `--new` sessions. Overridable for
/// daemons whose PATH differs from the user's shell.
fn opencode_bin() -> String {
    std::env::var("MDRV_OC_OPENCODE_BIN")
        .ok()
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| "opencode".to_owned())
}

/// Create a session and deliver `text` as its first turn by running
/// `opencode run` in `dir` (cwd is how the project is chosen). Returns the
/// created session's id when the run's JSON event stream carries one.
fn run_new_session(
    bin: &str,
    dir: &str,
    title: Option<&str>,
    agent: Option<&str>,
    model: Option<&str>,
    text: &str,
) -> Result<Option<String>> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("run").arg("--format").arg("json");
    if let Some(t) = title {
        cmd.arg("--title").arg(t);
    }
    if let Some(a) = agent {
        cmd.arg("--agent").arg(a);
    }
    if let Some(m) = model {
        cmd.arg("--model").arg(m);
    }
    // `--` so a prompt that starts with `-` is not read as flags.
    cmd.arg("--").arg(text);
    cmd.current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = cmd
        .output()
        .with_context(|| format!("running {bin} run in {dir}"))?;
    if !out.status.success() {
        let mut detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if detail.is_empty() {
            detail = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
        return Err(oc::error::Error::External {
            cmd: format!("{bin} run (in {dir})"),
            detail,
        }
        .into());
    }
    Ok(first_session_id(&out.stdout))
}

/// First `"sessionID"` in the run's newline-delimited JSON event stream.
/// Non-JSON lines are skipped; no match means the id is unknown.
fn first_session_id(stdout: &[u8]) -> Option<String> {
    for line in String::from_utf8_lossy(stdout).lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(id) = v.get("sessionID").and_then(|s| s.as_str()) {
            return Some(id.to_owned());
        }
    }
    None
}

/// Immediate `--new` delivery: spawn, then confirm with the created id.
fn deliver_new_now(
    dir: &str,
    title: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    text: &str,
) -> Result<()> {
    let bin = opencode_bin();
    println!("▸ creating a session in {dir} ({bin} run)…");
    let created = run_new_session(
        &bin,
        dir,
        title.as_deref(),
        agent.as_deref(),
        model.as_deref(),
        text,
    )?;
    match created {
        Some(id) => println!("✓ created {id} in {dir}"),
        None => println!("✓ created a session in {dir}"),
    }
    Ok(())
}

/// Queue a `--new` job: delivery creates the session in `dir` and sends the
/// text as its first turn. No session exists yet, so `session_id` stays
/// empty until delivery backfills it from the run's output.
fn schedule_new_job(
    dir: &str,
    title: Option<String>,
    text: &str,
    due_ms: i64,
    agent: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let model = model
        .map(|m| parse_model(&m))
        .transpose()?
        .map(|(provider, id)| ModelRef { provider, id });

    let mut job = Job {
        id: String::new(),
        created_ms: schedule::now_ms(),
        due_ms,
        session_id: String::new(),
        session_title: title,
        new_dir: Some(dir.to_owned()),
        text: text.to_owned(),
        agent,
        model,
        state: JobState::Pending,
        attempts: 0,
        last_attempt_ms: None,
        last_error: None,
        held_ms: None,
        held_reason: None,
        done_ms: None,
    };

    let job_id = Queue::with_locked(|q| {
        job.id = q.new_job_id();
        q.jobs.push(job.clone());
        Ok(job.id.clone())
    })?;

    warn_if_past(due_ms);
    quota_hint(&job);
    if !schedule::daemon_running() {
        eprintln!(
            "⚠ no mdrv-oc daemon is running — the prompt will wait until you start one:\n  mdrv-oc daemon"
        );
    }
    println!(
        "⏱ scheduled {job_id} → new session in {dir} due {}",
        schedule::format_ms(due_ms)
    );
    Ok(())
}

/// `session prompt list` — pending first (soonest due at top), then finished.
pub(crate) fn cmd_prompt_list(output: Output) -> Result<()> {
    let q = Queue::load()?;
    let mut pending: Vec<&Job> = q
        .jobs
        .iter()
        .filter(|j| matches!(j.state, JobState::Pending | JobState::Delivering))
        .collect();
    pending.sort_by_key(|j| (j.due_ms, j.id.clone()));
    let mut finished: Vec<&Job> = q
        .jobs
        .iter()
        .filter(|j| matches!(j.state, JobState::Delivered | JobState::Failed))
        .collect();
    finished.sort_by_key(|j| (j.done_ms.unwrap_or(0), j.id.clone()));

    let payload = serde_json::json!({
        "pending": pending.iter().map(|j| serde_json::json!({
            "id": j.id,
            "due": schedule::format_ms(j.due_ms),
            "due_ms": j.due_ms,
            "session": j.session_id,
            "dir": j.new_dir,
            "title": j.session_title,
            "text": j.text,
            "attempts": j.attempts,
            "state": j.state,
            "last_error": j.last_error,
            "held": j.held_reason,
        })).collect::<Vec<_>>(),
        "recent": finished.iter().rev().take(20).map(|j| serde_json::json!({
            "id": j.id,
            "state": j.state,
            "session": j.session_id,
            "dir": j.new_dir,
            "title": j.session_title,
            "text": j.text,
            "last_error": j.last_error,
        })).collect::<Vec<_>>(),
    });
    output.emit(&payload, || {
        if pending.is_empty() && finished.is_empty() {
            println!("no scheduled or recent prompts");
            return;
        }
        if !pending.is_empty() {
            println!("pending:");
            for j in pending {
                let mut note = String::new();
                if j.attempts > 0 {
                    note.push_str(&format!(
                        ", attempt {}/{}: {}",
                        j.attempts + 1,
                        schedule::MAX_ATTEMPTS,
                        j.last_error.as_deref().unwrap_or("waiting to retry")
                    ));
                }
                if let Some(reason) = &j.held_reason {
                    note.push_str(&format!(", held: {reason}"));
                }
                println!(
                    "  {}  {}  {} [{}]\n        {}{}",
                    j.id,
                    schedule::format_ms(j.due_ms),
                    job_label(j),
                    job_target(j),
                    first_line(&j.text, 90),
                    note,
                );
            }
        }
        if !finished.is_empty() {
            println!("recent:");
            for j in finished.iter().rev().take(20) {
                let state = match j.state {
                    JobState::Delivered => "✓ delivered",
                    JobState::Failed => "✗ failed",
                    _ => "…",
                };
                let mut line = format!(
                    "  {}  {}  {} [{}]  {}",
                    j.id,
                    state,
                    job_label(j),
                    job_target(j),
                    first_line(&j.text, 60),
                );
                if let Some(err) = &j.last_error {
                    line.push_str(&format!(" — {err}"));
                }
                println!("{line}");
            }
        }
    });
    Ok(())
}

/// Where a prompt lands: the target session id — or, for a `--new` job that
/// has not run yet, the directory its session will be created in.
fn job_target(j: &Job) -> String {
    match &j.new_dir {
        Some(dir) if j.session_id.is_empty() => format!("new in {dir}"),
        _ => j.session_id.clone(),
    }
}

/// The job's display label: the session title, or a fallback for `--new`
/// jobs (no title was asked for) and old-style jobs alike.
fn job_label(j: &Job) -> &str {
    match j.session_title.as_deref() {
        Some(t) => t,
        None if j.new_dir.is_some() => "(new session)",
        None => "?",
    }
}

/// `session prompt cancel <id|prefix>`
pub(crate) fn cmd_prompt_cancel(id: &str, output: Output) -> Result<()> {
    // The closure must speak the library's error type (`oc::Error`); the
    // `?` at the call site converts it into anyhow for main.
    let removed = Queue::with_locked(|q| {
        let idx = q.find_job(id)?;
        q.cancel_job(idx, None)
    })?;
    let removed = format!(
        "✗ cancelled {} → {} at {}",
        removed.id,
        removed.session_title.as_deref().unwrap_or("?"),
        schedule::format_ms(removed.due_ms)
    );
    output.emit(&serde_json::json!({ "cancelled": removed }), || {
        println!("{removed}")
    });
    Ok(())
}

/// `session prompt edit <id|prefix>` — change text, target session, or due
/// time of a pending job. Every field is optional; at least one is required.
pub(crate) struct EditArgs {
    pub id: String,
    pub text: Option<String>,
    pub file: Option<std::path::PathBuf>,
    pub session: Option<String>,
    pub at: Option<String>,
    pub in_: Option<String>,
    pub url: Option<String>,
}

pub(crate) fn cmd_prompt_edit(args: EditArgs, output: Output) -> Result<()> {
    use mdrv_oc::schedule::{JobExpect, JobPatch};

    if args.text.is_none()
        && args.file.is_none()
        && args.session.is_none()
        && args.at.is_none()
        && args.in_.is_none()
    {
        bail!("nothing to edit: pass --text/--file, --session, or --at/--in");
    }

    // Parse the time before taking the queue lock so a typo fails fast.
    let due_ms = if args.at.is_some() || args.in_.is_some() {
        Some(schedule::parse_due(
            args.at.as_deref(),
            args.in_.as_deref(),
            &jiff::ZonedDateTime::now(),
        )?)
    } else {
        None
    };

    let text = match (&args.text, &args.file) {
        (Some(text), _) => {
            if text.trim().is_empty() {
                bail!("prompt text is empty");
            }
            Some(text.clone())
        }
        (None, Some(path)) if path.as_os_str() == "-" => Some(read_stdin()?),
        (None, Some(path)) => Some(
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        ),
        (None, None) => None,
    };

    // A --new job has no session id yet; reject a swap before the (possibly
    // unreachable) server is queried. update_job re-checks under the lock.
    if args.session.is_some() {
        let creates_session = Queue::load().ok().and_then(|q| {
            q.find_job(&args.id)
                .ok()
                .map(|idx| q.jobs[idx].new_dir.is_some())
        });
        if creates_session == Some(true) {
            bail!(
                "job {} creates a new session; it has no session id to retarget — cancel it and schedule a new one",
                args.id
            );
        }
    }

    let session = args
        .session
        .as_deref()
        .map(|sel| resolve_session_swap(args.url.as_deref(), sel))
        .transpose()?;

    let mut changed: Vec<&str> = Vec::new();
    if text.is_some() {
        changed.push("text");
    }
    if session.is_some() {
        changed.push("session");
    }
    if due_ms.is_some() {
        changed.push("due");
    }

    let patch = JobPatch {
        text,
        session,
        due_ms,
    };
    let updated = Queue::with_locked(|q| {
        let idx = q.find_job(&args.id)?;
        // The CLI read the job under the same lock, so this cannot be stale;
        // `update_job` still enforces the in-flight and finished rules.
        let expect = JobExpect::of(&q.jobs[idx]);
        q.update_job(idx, &expect, &patch)
    })?;

    warn_if_past(updated.due_ms);
    let summary = format!(
        "✓ updated {} ({}): {} · due {}",
        updated.id,
        updated
            .session_title
            .as_deref()
            .unwrap_or(&updated.session_id),
        changed.join(", "),
        schedule::format_ms(updated.due_ms)
    );
    output.emit(&serde_json::json!({ "updated": updated }), || {
        println!("{summary}")
    });
    Ok(())
}

/// Resolve a new `--session` value for an edit: a running server makes it
/// strict (exact id or unique prefix, as at creation); with no server the id
/// is accepted unvalidated, because delivery retries and reports the failure.
fn resolve_session_swap(url: Option<&str>, sel: &str) -> Result<oc::schedule::SessionSwap> {
    let swap = |title| oc::schedule::SessionSwap {
        id: sel.to_owned(),
        title,
    };
    let ep = match server::resolve_endpoint(url) {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("⚠ no OpenCode server ({e:#}); accepting {sel:?} unvalidated");
            return Ok(swap(None));
        }
    };
    let all = server::sessions(&ep, 1000)?;
    if let [one] = all.iter().filter(|s| s.id == sel).collect::<Vec<_>>()[..] {
        return Ok(swap(one.title.clone()));
    }
    let prefix: Vec<_> = all.iter().filter(|s| s.id.starts_with(sel)).collect();
    match prefix.len() {
        1 => Ok(swap(prefix[0].title.clone())),
        0 => {
            eprintln!(
                "⚠ no server session matches {sel:?} ({} known); accepted unvalidated",
                all.len()
            );
            Ok(swap(None))
        }
        n => bail!(
            "{sel:?} matched {n} sessions; use a longer prefix:\n{}",
            prefix
                .iter()
                .take(8)
                .map(|s| format!("  • {}", display_id_title(s)))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

pub(crate) fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    match s.lines().count() {
        1 => truncate_str(line, max),
        n => format!("{} …(+{} lines)", truncate_str(line, max), n - 1),
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

/// `session list --server` — the absorbed `opencode-sessions`.
pub(crate) fn cmd_session_list_server(
    directory: Option<&str>,
    limit: u32,
    output: Output,
) -> Result<()> {
    let ep = server::resolve_endpoint(None).context("locating the OpenCode server")?;
    let list = match directory {
        Some(dir) => server::sessions_in(&ep, dir, limit)?,
        None => server::sessions(&ep, limit)?,
    };
    let payload = serde_json::json!(
        list.iter()
            .map(|s| serde_json::json!({
                "id": s.id,
                "title": s.title,
                "directory": s.directory,
                "updated_ms": s.updated_ms,
            }))
            .collect::<Vec<_>>()
    );
    output.emit(&payload, || {
        if list.is_empty() {
            println!("(no sessions)");
            return;
        }
        for s in &list {
            println!(
                "{}  {}  {}  {}",
                schedule::format_ms(s.updated_ms),
                s.id,
                s.title.as_deref().unwrap_or("-"),
                s.directory.as_deref().unwrap_or("-"),
            );
        }
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// daemon
// ---------------------------------------------------------------------------

/// `mdrv-oc daemon` — single-instance, foreground delivery loop.
pub(crate) fn cmd_daemon(once: bool) -> Result<()> {
    let lock_path = schedule::daemon_lock_path()?;
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(&lock_path)?;
    lock.try_lock().map_err(|_| {
        anyhow::anyhow!(
            "another mdrv-oc daemon is already running (lock: {})",
            lock_path.display()
        )
    })?;

    if once {
        return tick_once();
    }

    eprintln!(
        "mdrv-oc daemon watching {} (ctrl-c to stop)",
        Queue::path()?.display()
    );
    loop {
        if let Err(e) = tick_once() {
            // A dead server must not kill the daemon — the queue keeps the
            // jobs and the next tick retries.
            eprintln!("⚠ tick failed: {e:#}");
        }
        std::thread::sleep(Duration::from_secs(20));
    }
}

/// `daemon status` — is the daemon running, what does the queue hold, and
/// what has the quota guard been doing lately.
pub(crate) fn cmd_daemon_status(out: Output) -> Result<()> {
    let running = schedule::daemon_running();
    let dir = schedule::data_dir()?;
    let (counts, next) = oc::schedule::Queue::with_locked(|q| {
        let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut next: Option<(String, i64, String)> = None;
        for job in &q.jobs {
            *counts.entry(job.state_str()).or_default() += 1;
            if job.state == oc::schedule::JobState::Pending
                && next.as_ref().is_none_or(|(_, due, _)| job.due_ms < *due)
            {
                next = Some((
                    job.id.clone(),
                    job.due_ms,
                    job.text.lines().next().unwrap_or("").to_owned(),
                ));
            }
        }
        Ok((counts, next))
    })?;
    let guard: Vec<(String, String, String, String, String)> = oc::quota::guard::read_log(5);
    let arbiter = oc::quota::arbiter::enforce::read_log(5);
    let config = oc::config::Config::load();
    let config_error = config.as_ref().err().map(|e| one_line(&e.to_string()));
    let arbiter_enabled = config.as_ref().map(|c| c.arbiter.enabled).unwrap_or(false);

    out.emit(
        &serde_json::json!({
            "daemon_running": running,
            "config_error": config_error.as_deref(),
            "data_dir": dir.display().to_string(),
            "jobs": counts,
            "next_due": next.as_ref().map(|(id, due, text)| serde_json::json!({
                "id": id,
                "due_ms": due,
                "text": text,
            })),
            "guard": guard.iter().map(|(time, kind, session, provider, pct)| serde_json::json!({
                "time": time,
                "action": kind,
                "session": session,
                "provider": provider,
                "pct": pct,
            })).collect::<Vec<_>>(),
            "arbiter": {
                "enabled": arbiter_enabled,
                "log": arbiter.iter().map(|(time, kind, session, detail)| serde_json::json!({
                    "time": time,
                    "action": kind,
                    "session": session,
                    "detail": detail,
                })).collect::<Vec<_>>(),
            },
        }),
        || {
            println!(
                "{}",
                if running {
                    "daemon: running"
                } else {
                    "daemon: not running"
                }
            );
            if let Some(e) = &config_error {
                println!("config: invalid — {e}");
                println!("  the guard and the arbiter stand down; scheduled prompts are held until it parses");
            }
            println!("data dir: {}", dir.display());
            let order = ["pending", "delivering", "delivered", "failed"];
            let parts: Vec<String> = order
                .iter()
                .filter_map(|k| counts.get(*k).map(|n| format!("{n} {k}")))
                .collect();
            println!(
                "queue: {}",
                if parts.is_empty() {
                    "empty".to_owned()
                } else {
                    parts.join(", ")
                }
            );
            match &next {
                Some((id, due, text)) => {
                    let clock = jiff::Timestamp::from_millisecond(*due)
                        .ok()
                        .map(|ts| {
                            ts.to_zoned_datetime(jiff::ZonedDateTime::now().time_zone().clone())
                        })
                        .map(|z| z.strftime("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| format!("{due}ms"));
                    println!("next due: {id} at {clock} — {text}");
                }
                None => println!("next due: nothing pending"),
            }
            if guard.is_empty() {
                println!("guard: no actions logged yet");
            } else {
                println!("guard (last {}):", guard.len());
                for (time, kind, session, provider, pct) in &guard {
                    println!("  {time}  {kind:<7} {session}  {provider}  {pct}%");
                }
            }
            if !arbiter_enabled {
                println!("arbiter: disabled");
            } else if arbiter.is_empty() {
                println!("arbiter: enabled, no actions logged yet");
            } else {
                println!("arbiter (last {}):", arbiter.len());
                for (time, kind, session, detail) in &arbiter {
                    println!("  {time}  {kind:<8} {session}  {detail}");
                }
            }
        },
    );
    Ok(())
}

/// One pass: fire everything due, then persist the outcomes.
fn tick_once() -> Result<()> {
    let now = schedule::now_ms();

    // Phase 0: the quota guard — refresh readings and warn/interrupt the
    // running sessions they apply to. Its report also says which providers
    // are at stop, for holding scheduled prompts below.
    let report = guard::tick();
    let cfg = Config::load();
    // An unreadable config holds every due prompt below: the guard has
    // stood down, so nothing knows which providers are at stop.
    let config_error = cfg.as_ref().err().map(|e| e.to_string());
    let holds = if cfg
        .as_ref()
        .map(|c| c.quota.guard.hold_scheduled)
        .unwrap_or(true)
    {
        report.stopped
    } else {
        Vec::new()
    };

    // Phase 0b: the arbiter — pick the model for this hour and quota, and
    // move running sessions (and the agents' default) onto it. It takes the
    // guard's report so a session the guard just moved is not taken for one
    // moved by hand. A failure here must not hold the prompts.
    if let Ok(cfg) = &cfg
        && cfg.arbiter.enabled
        && let Err(e) = arbiter::enforce::tick(cfg, &report.routed)
    {
        eprintln!("arbiter: {e}");
    }

    // Phase 1: claim due jobs under the lock. A job aimed at a provider at
    // stop is held instead: not claimed, no attempt counted, shown as
    // `held` in `session prompt list`.
    let claimed: Vec<Job> = Queue::with_locked(|q| {
        let mut claimed = Vec::new();
        for job in q.jobs.iter_mut() {
            if !job.due_for_delivery(now) {
                continue;
            }
            if let Some(reason) = hold_reason(
                job,
                config_error.as_deref(),
                &holds,
                &report.session_providers,
            ) {
                if job.held_reason.as_deref() != Some(reason.as_str()) {
                    eprintln!("⏸ holding {} ({reason})", job.id);
                }
                job.held_ms = Some(now);
                job.held_reason = Some(reason);
                continue;
            }
            job.held_ms = None;
            job.held_reason = None;
            job.state = JobState::Delivering;
            job.attempts += 1;
            job.last_attempt_ms = Some(now);
            claimed.push(job.clone());
        }
        Ok(claimed)
    })?;
    if claimed.is_empty() {
        return Ok(());
    }

    // Phase 2: deliver outside the lock. Endpoint resolution is per-tick so a
    // server that starts *later* is picked up automatically.
    let mut outcomes: Vec<(String, Result<Option<String>, String>)> = Vec::new(); // (id, created-session-id | error)
    let ep = match server::resolve_endpoint(None) {
        Ok(ep) => Some(ep),
        Err(e) => {
            eprintln!("⚠ no server reachable yet: {e:#}");
            None
        }
    };
    for job in &claimed {
        let outcome = match (ep.as_ref(), job.new_dir.as_deref()) {
            // A --new job delivers via `opencode run` in its directory —
            // no server needed, so it fires even while the server is down.
            (_, Some(dir)) => deliver_new_job(job, dir).map_err(|e| format!("{e:#}")),
            (None, None) => Err("no OpenCode server reachable".to_owned()),
            (Some(ep), None) => deliver_job(ep, job).map_err(|e| format!("{e:#}")),
        };
        match &outcome {
            Ok(Some(created)) => eprintln!(
                "✓ delivered {} → new session {} ({})",
                job.id,
                created,
                job.new_dir.as_deref().unwrap_or("?")
            ),
            Ok(None) => eprintln!(
                "✓ delivered {} → {} ({})",
                job.id,
                job.session_title.as_deref().unwrap_or("?"),
                job.session_id
            ),
            Err(e) => eprintln!("✗ {} failed: {e}", job.id),
        }
        outcomes.push((job.id.clone(), outcome));
    }

    // Phase 3: record outcomes under the lock.
    Queue::with_locked(|q| {
        for (id, outcome) in &outcomes {
            let Some(job) = q.jobs.iter_mut().find(|j| &j.id == id) else {
                continue;
            };
            match outcome {
                Ok(created) => {
                    job.state = JobState::Delivered;
                    job.done_ms = Some(schedule::now_ms());
                    job.last_error = None;
                    // A --new job learns its session id from its run.
                    if let Some(created) = created {
                        job.session_id = created.clone();
                    }
                }
                Err(e) => {
                    job.last_error = Some(e.clone());
                    if job.attempts >= schedule::MAX_ATTEMPTS {
                        job.state = JobState::Failed;
                        job.done_ms = Some(schedule::now_ms());
                    } else {
                        job.state = JobState::Pending; // retried after RETRY_INTERVAL_MS
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Why this due job must wait. While the config cannot be read, every job
/// waits: the guard has stood down, so sending could burn a stopped quota.
/// Otherwise a job waits when its target provider is at stop. The provider
/// is the job's explicit `--model` override, else the target session's
/// current model provider (from the guard's session scan).
fn hold_reason(
    job: &Job,
    config_error: Option<&str>,
    stopped: &[(String, String)],
    session_providers: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    if let Some(e) = config_error {
        return Some(format!(
            "the config cannot be read, so nothing is sent until it parses — {}",
            one_line(e)
        ));
    }
    let provider = job
        .model
        .as_ref()
        .map(|m| m.provider.clone())
        .or_else(|| session_providers.get(&job.session_id).cloned())?;
    stopped
        .iter()
        .find(|(p, _)| *p == provider)
        .map(|(_, label)| format!("{label} quota is exhausted — held until it resets"))
}

/// An error as one table-friendly line: whitespace collapsed, length capped.
fn one_line(text: &str) -> String {
    const CAP: usize = 200;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= CAP {
        return flat;
    }
    let head: String = flat.chars().take(CAP).collect();
    format!("{head}…")
}

/// Deliver one job: optional agent/model switch, then the prompt POST.
fn deliver_job(ep: &Endpoint, job: &Job) -> anyhow::Result<Option<String>> {
    if let Some(agent) = &job.agent {
        server::switch_agent(ep, &job.session_id, agent)
            .with_context(|| format!("switching agent to {agent:?}"))?;
    }
    if let Some(m) = &job.model {
        server::switch_model(ep, &job.session_id, &m.provider, &m.id)
            .with_context(|| format!("switching model to {}/{}", m.provider, m.id))?;
    }
    server::prompt(ep, &job.session_id, &job.text).context("prompt delivery failed")?;
    Ok(None)
}

/// Deliver a `--new` job: spawn `opencode run` in the job's directory and
/// return the created session's id for backfilling.
fn deliver_new_job(job: &Job, dir: &str) -> anyhow::Result<Option<String>> {
    let model = job
        .model
        .as_ref()
        .map(|m| format!("{}/{}", m.provider, m.id));
    run_new_session(
        &opencode_bin(),
        dir,
        job.session_title.as_deref(),
        job.agent.as_deref(),
        model.as_deref(),
        &job.text,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pending job with no explicit model, so its provider is whatever the
    /// guard's session scan says.
    fn due_job(session: &str) -> Job {
        Job {
            id: format!("sch_{session}"),
            created_ms: 0,
            due_ms: 0,
            session_id: session.to_owned(),
            session_title: None,
            new_dir: None,
            text: "ping".to_owned(),
            agent: None,
            model: None,
            state: JobState::Pending,
            attempts: 0,
            last_attempt_ms: None,
            last_error: None,
            held_ms: None,
            held_reason: None,
            done_ms: None,
        }
    }

    #[test]
    fn an_unreadable_config_holds_every_due_job() {
        let error = "config.toml: TOML parse error at line 7\n  |\n7 | x =\n  | ^";
        for session in ["ses_a", "ses_b", "ses_unknown"] {
            let sessions =
                std::collections::BTreeMap::from([("ses_a".to_owned(), "zaleris".to_owned())]);
            let reason = hold_reason(&due_job(session), Some(error), &[], &sessions)
                .expect("held while the config cannot be read");
            assert!(reason.starts_with("the config cannot be read"), "{reason}");
            // The multi-line parse error arrives as one line.
            assert!(reason.ends_with("at line 7 | 7 | x = | ^"), "{reason}");
            assert!(!reason.contains('\n'), "{reason}");
        }
        // A long error is capped to one table cell's worth.
        let long = "x".repeat(500);
        let reason = hold_reason(&due_job("ses_a"), Some(&long), &[], &Default::default()).unwrap();
        assert!(reason.ends_with('…'), "{reason}");
        assert!(reason.chars().count() < 300, "{}", reason.chars().count());
    }

    #[test]
    fn a_readable_config_holds_only_jobs_on_a_stopped_provider() {
        let stopped = [("zaleris".to_owned(), "Zaleris".to_owned())];
        let sessions = std::collections::BTreeMap::from([
            ("ses_a".to_owned(), "zaleris".to_owned()),
            ("ses_b".to_owned(), "openkodo".to_owned()),
        ]);
        let reason = hold_reason(&due_job("ses_a"), None, &stopped, &sessions).unwrap();
        assert!(
            reason.starts_with("Zaleris quota is exhausted — held until it resets"),
            "{reason}"
        );
        assert_eq!(
            hold_reason(&due_job("ses_b"), None, &stopped, &sessions),
            None
        );
        assert_eq!(
            hold_reason(&due_job("ses_unknown"), None, &stopped, &sessions),
            None
        );
        assert_eq!(hold_reason(&due_job("ses_a"), None, &[], &sessions), None);
    }

    #[test]
    fn first_session_id_reads_the_event_stream() {
        // Non-JSON lines are skipped; the first sessionID wins.
        let out = concat!(
            "starting…\n",
            r#"{"type":"step_start"}"#,
            "\n",
            r#"{"type":"session.created","sessionID":"ses_created"}"#,
            "\n",
            r#"{"type":"session.created","sessionID":"ses_other"}"#,
            "\n",
        );
        assert_eq!(
            first_session_id(out.as_bytes()).as_deref(),
            Some("ses_created")
        );
        assert!(first_session_id(b"").is_none());
        assert!(first_session_id(b"no json here").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_new_session_spawns_in_dir_and_parses_the_id() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(format!("mdrv-oc-new-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let bin = tmp.join("fake-opencode");
        std::fs::write(
            &bin,
            "#!/bin/sh\nprintf '{\"type\":\"session.created\",\"sessionID\":\"ses_fake\"}\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let id = run_new_session(
            bin.to_str().unwrap(),
            tmp.to_str().unwrap(),
            Some("t"),
            Some("build"),
            Some("p/m"),
            "hello",
        )
        .unwrap();
        assert_eq!(id.as_deref(), Some("ses_fake"));

        // A failing child surfaces its output through Error::External.
        std::fs::write(&bin, "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        let err = run_new_session(
            bin.to_str().unwrap(),
            tmp.to_str().unwrap(),
            None,
            None,
            None,
            "hello",
        )
        .unwrap_err();
        assert!(err.to_string().contains("boom"));

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    fn args(dir: Option<std::path::PathBuf>) -> PromptArgs {
        PromptArgs {
            text: vec!["hi".into()],
            file: None,
            session: None,
            new: true,
            dir,
            title: None,
            at: None,
            in_: None,
            agent: None,
            model: None,
            url: None,
        }
    }

    #[test]
    fn new_dir_requires_an_existing_directory() {
        assert!(new_dir(&args(None)).is_err()); // --dir missing

        let missing = Some(std::path::PathBuf::from("/no-such-mdrv-oc-test-dir"));
        assert!(new_dir(&args(missing)).is_err());

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            new_dir(&args(Some(dir.clone()))).unwrap(),
            dir.to_string_lossy()
        );
    }
}
