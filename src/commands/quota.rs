// ---------------------------------------------------------------------------
// commands/quota.rs — the `mdrv-oc quota` family: ask the providers now
// (`check`), show the stored readings (`status`), browse the kept samples
// (`history`), watch a live refresh loop (`watch`), list what is in effect
// (`list`), and try a spec against a recorded response (`test`).
//
// Handlers stay free of clap and return the process exit code: 0 ok,
// 3 warn, 4 stop, 5 unknown (see `quota::snapshot::Level::exit_code`).
// ---------------------------------------------------------------------------

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use mdrv_oc as oc;
use mdrv_oc::config::{self, Config};
use mdrv_oc::quota::format as fmt;
use mdrv_oc::quota::snapshot::{QuotaSnapshot, Sample, Store};
use mdrv_oc::quota::source::{self, Source};
use mdrv_oc::quota::spec::{Credential, Spec};
use mdrv_oc::schedule::now_ms;
use serde_json::json;

use super::Output;

// ---------------------------------------------------------------------------
// check / status
// ---------------------------------------------------------------------------

/// `quota check [PROVIDERS]…` — fetch every selected provider now, store the
/// readings, and render them.
pub(crate) fn cmd_quota_check(
    providers: &[String],
    all_windows: bool,
    format_name: &str,
    custom_template: Option<&str>,
    colour: bool,
    out: Output,
) -> Result<i32> {
    let cfg = Config::load()?;
    let selected = selected_sources(&cfg, providers)?;
    let mut snapshots = source::refresh(&selected, &cfg, true)?;
    if all_windows {
        // `--all` treats every window as display-worthy for this render.
        for snap in &mut snapshots {
            for w in &mut snap.windows {
                w.display = true;
            }
        }
    }
    render_snapshots(&snapshots, &cfg, format_name, custom_template, colour, out)
}

/// `quota status [PROVIDERS]…` — show what was last stored. Sources whose
/// reading is older than `--max-age` (default: their refresh interval) are
/// refreshed first, unless `--offline`.
pub(crate) fn cmd_quota_status(
    providers: &[String],
    offline: bool,
    max_age_secs: Option<u64>,
    format_name: &str,
    custom_template: Option<&str>,
    colour: bool,
    out: Output,
) -> Result<i32> {
    let cfg = Config::load()?;
    let selected = selected_sources(&cfg, providers)?;
    let now = now_ms();
    if !offline {
        refresh_due(&selected, &cfg, max_age_secs, now)?;
    }
    let snapshots = snapshots_from_store(&selected, &cfg, now)?;
    render_snapshots(&snapshots, &cfg, format_name, custom_template, colour, out)
}

/// Refresh the selected sources whose stored reading is due. A missing
/// store or a provider that was never read is always due.
fn refresh_due(
    selected: &[Source],
    cfg: &Config,
    max_age_secs: Option<u64>,
    now: i64,
) -> Result<()> {
    let store = Store::load()?;
    let due: Vec<Source> = selected
        .iter()
        .filter(|src| older_than(&store, src, max_age_secs, cfg, now))
        .cloned()
        .collect();
    if !due.is_empty() {
        source::refresh(&due, cfg, true)?;
    }
    Ok(())
}

/// The selected sources in order, straight from the store; a provider that
/// was never read becomes an empty `unknown` snapshot.
fn snapshots_from_store(selected: &[Source], cfg: &Config, now: i64) -> Result<Vec<QuotaSnapshot>> {
    let store = Store::load()?;
    Ok(selected
        .iter()
        .map(|src| match store.providers.get(src.id()) {
            Some(snap) => {
                let mut snap = snap.clone();
                snap.stale = snap.is_stale(interval_of(src, cfg), now);
                snap
            }
            None => QuotaSnapshot::empty(src.id(), src.label()),
        })
        .collect())
}

/// Is the stored reading older than `--max-age` (or, by default, the
/// provider's own refresh interval)?
fn older_than(
    store: &Store,
    src: &Source,
    max_age_secs: Option<u64>,
    cfg: &Config,
    now: i64,
) -> bool {
    let max_ms = max_age_secs
        .unwrap_or_else(|| interval_of(src, cfg))
        .saturating_mul(1000) as i64;
    match store.providers.get(src.id()) {
        Some(snap) => snap.fetched_at_ms.map_or(i64::MAX, |at| now - at) >= max_ms,
        None => true,
    }
}

/// The sources the command should act on, resolved from the config.
fn selected_sources(cfg: &Config, providers: &[String]) -> Result<Vec<Source>> {
    let sources = source::load(cfg, &config::config_path()?)?;
    let wanted = source::select(&sources, providers)?;
    Ok(wanted.into_iter().cloned().collect())
}

/// Print the snapshots (JSON array or rendered lines) and return the worst
/// level's exit code.
fn render_snapshots(
    snapshots: &[QuotaSnapshot],
    cfg: &Config,
    format_name: &str,
    custom_template: Option<&str>,
    colour: bool,
    out: Output,
) -> Result<i32> {
    let template = template_for(cfg, format_name, custom_template)?;
    out.emit(&snapshots, || {
        for line in source::lines(snapshots, &template, colour) {
            println!("{line}");
        }
    });
    Ok(snapshots
        .iter()
        .map(|snap| snap.level.exit_code())
        .max()
        .unwrap_or(0))
}

/// The template to render: `--template` wins, then the config override for
/// the named format, then the built-in text.
pub(crate) fn template_for(
    cfg: &Config,
    format_name: &str,
    custom: Option<&str>,
) -> Result<String> {
    if let Some(text) = custom {
        fmt::validate(text).map_err(|e| anyhow!("--template: {e}"))?;
        return Ok(text.to_owned());
    }
    if let Some(text) = cfg.quota.format.get(format_name) {
        return Ok(text.to_owned());
    }
    match format_name {
        "line" => Ok(fmt::DEFAULT_LINE.to_owned()),
        "detail" => Ok(fmt::DEFAULT_DETAIL.to_owned()),
        "warn" => Ok(fmt::DEFAULT_WARN.to_owned()),
        "stop" => Ok(fmt::DEFAULT_STOP.to_owned()),
        other => bail!("unknown format {other:?} (known: line, detail, warn, stop)"),
    }
}

// ---------------------------------------------------------------------------
// history / watch
// ---------------------------------------------------------------------------

/// One provider's row of `quota history`.
#[derive(serde::Serialize)]
struct HistoryRow {
    provider: String,
    label: String,
    samples: Vec<Sample>,
    first_pct: Option<f64>,
    last_pct: Option<f64>,
    min_pct: Option<f64>,
    max_pct: Option<f64>,
}

/// `quota history [PROVIDERS]… [--hours N]` — the primary-window readings
/// kept in the store (up to 24 h), as a sparkline summary or raw JSON.
pub(crate) fn cmd_quota_history(providers: &[String], hours: u64, out: Output) -> Result<()> {
    if hours == 0 {
        bail!("--hours must be at least 1");
    }
    let cfg = Config::load()?;
    let selected = selected_sources(&cfg, providers)?;
    let store = Store::load()?;
    let now = now_ms();
    let cutoff = now - (hours.saturating_mul(3_600_000) as i64);
    let rows: Vec<HistoryRow> = selected
        .iter()
        .map(|src| {
            let mut samples: Vec<Sample> = store
                .history
                .get(src.id())
                .map(|all| all.iter().copied().filter(|s| s.at_ms >= cutoff).collect())
                .unwrap_or_default();
            samples.sort_by_key(|s| s.at_ms);
            let first_pct = samples.first().map(|s| s.pct);
            let last_pct = samples.last().map(|s| s.pct);
            let min_pct = samples.iter().map(|s| s.pct).reduce(f64::min);
            let max_pct = samples.iter().map(|s| s.pct).reduce(f64::max);
            HistoryRow {
                provider: src.id().to_owned(),
                label: src.label().to_owned(),
                samples,
                first_pct,
                last_pct,
                min_pct,
                max_pct,
            }
        })
        .collect();
    out.emit(&rows, || {
        for row in &rows {
            let title = format!("{} ({})", row.label, row.provider);
            let Some(first) = row.samples.first() else {
                println!("{title}  no readings in the last {hours}h");
                continue;
            };
            let last = row.samples.last().expect("non-empty");
            let spark = fmt::sparkline(&row.samples, 40);
            if row.samples.len() == 1 {
                println!(
                    "{title}  {spark}  {}  · 1 reading at {}",
                    fmt::fmt_pct(first.pct),
                    fmt::fmt_when(first.at_ms, now)
                );
            } else {
                let span = last.at_ms.saturating_sub(first.at_ms);
                println!(
                    "{title}  {spark}  {} → {}  · {} readings over {}",
                    fmt::fmt_pct(first.pct),
                    fmt::fmt_pct(last.pct),
                    row.samples.len(),
                    fmt::fmt_duration(span),
                );
            }
        }
    });
    Ok(())
}

/// `quota watch [PROVIDERS]…` — refresh due sources and redraw on a timer.
/// The display tick is independent of each provider's fetch interval, so
/// countdowns and burn rates move without hammering the APIs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_quota_watch(
    providers: &[String],
    interval_secs: u64,
    format_name: &str,
    custom_template: Option<&str>,
    colour: bool,
    count: Option<u32>,
    out: Output,
) -> Result<i32> {
    if interval_secs == 0 {
        bail!("--interval must be at least 1 second");
    }
    if count == Some(0) {
        bail!("--count must be at least 1");
    }
    let cfg = Config::load()?;
    let selected = selected_sources(&cfg, providers)?;
    let template = template_for(&cfg, format_name, custom_template)?;
    let tty = std::io::stdout().is_terminal();
    let max_frames = count.unwrap_or(u32::MAX);
    let mut frame = 0u32;
    let mut code;
    loop {
        let now = now_ms();
        refresh_due(&selected, &cfg, None, now)?;
        let snapshots = snapshots_from_store(&selected, &cfg, now_ms())?;
        code = snapshots
            .iter()
            .map(|snap| snap.level.exit_code())
            .max()
            .unwrap_or(0);
        if out.is_json() {
            println!("{}", serde_json::to_string(&snapshots).unwrap());
        } else {
            if tty {
                print!("\x1b[2J\x1b[H");
            } else if frame > 0 {
                println!();
            }
            println!(
                "mdrv-oc quota watch · {} · every {}s · Ctrl-C to stop",
                fmt::fmt_clock_secs(now),
                interval_secs
            );
            println!();
            for line in source::lines(&snapshots, &template, colour) {
                println!("{line}");
            }
        }
        let _ = std::io::stdout().flush();
        frame += 1;
        if frame >= max_frames {
            break;
        }
        std::thread::sleep(Duration::from_secs(interval_secs));
    }
    Ok(code)
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

/// One row of `quota list`.
#[derive(serde::Serialize)]
struct SourceRow<'a> {
    id: &'a str,
    label: &'a str,
    aliases: Vec<&'a str>,
    /// `spec` (declarative) or `command` (a program that prints snapshots).
    kind: &'static str,
    /// The file that defines it; absent for a compiled-in spec.
    origin: Option<String>,
    interval_secs: u64,
    warn_pct: f64,
    stop_pct: f64,
    /// Where the key may come from, in order.
    credentials: Vec<String>,
}

/// `quota list` — every source in effect, with its origin, cadence and
/// thresholds. This is the map of what `quota check` would ask.
pub(crate) fn cmd_quota_list(out: Output) -> Result<()> {
    let cfg = Config::load()?;
    let config_path = config::config_path()?;
    let sources = source::load(&cfg, &config_path)?;
    let rows: Vec<SourceRow> = sources
        .iter()
        .map(|src| row(src, &cfg, &config_path))
        .collect();

    out.emit(&rows, || {
        let id_width = rows.iter().map(|r| r.id.len()).max().unwrap_or(2).max(2);
        let label_width = rows.iter().map(|r| r.label.len()).max().unwrap_or(5).max(5);
        for r in &rows {
            println!(
                "{:<id_width$}  {:<label_width$}  {:<7}  {:>5}  warn {:.0} / stop {:.0}  {}",
                r.id,
                r.label,
                r.kind,
                fmt::fmt_duration((r.interval_secs * 1000) as i64),
                r.warn_pct,
                r.stop_pct,
                r.origin.as_deref().unwrap_or("builtin"),
            );
            if !r.credentials.is_empty() {
                println!("{:id_width$}  ↳ {}", "", r.credentials.join(", "));
            }
        }
    });
    Ok(())
}

/// The effective refresh cadence: the config override, else the source's
/// own `interval_secs`, else the global default.
fn interval_of(src: &Source, cfg: &Config) -> u64 {
    cfg.quota.interval_secs_or(src.id(), src.interval_secs())
}

fn row<'a>(src: &'a Source, cfg: &Config, config_path: &Path) -> SourceRow<'a> {
    let thresholds = |id: &str| cfg.quota.thresholds(id);
    match src {
        Source::Spec(spec) => SourceRow {
            id: &spec.id,
            label: &spec.label,
            aliases: spec.aliases.iter().map(String::as_str).collect(),
            kind: "spec",
            origin: spec
                .defined_in
                .as_ref()
                .map(|path| path.display().to_string()),
            interval_secs: interval_of(src, cfg),
            warn_pct: thresholds(&spec.id).warn_pct,
            stop_pct: thresholds(&spec.id).stop_pct,
            credentials: spec.credentials.iter().map(credential_hint).collect(),
        },
        Source::Command(plugin) => SourceRow {
            id: &plugin.id,
            label: &plugin.label,
            aliases: Vec::new(),
            kind: "command",
            origin: Some(config_path.display().to_string()),
            interval_secs: interval_of(src, cfg),
            warn_pct: thresholds(&plugin.id).warn_pct,
            stop_pct: thresholds(&plugin.id).stop_pct,
            credentials: Vec::new(),
        },
    }
}

/// `opencode:zai-coding-plan`, `env:ZHIPU_API_KEY`, `command:pass show …`.
fn credential_hint(credential: &Credential) -> String {
    match credential {
        Credential::Opencode(id) => format!("opencode:{id}"),
        Credential::Env(name) => format!("env:{name}"),
        Credential::Command(argv) => format!(
            "command:{}",
            argv.first().map(String::as_str).unwrap_or("…")
        ),
    }
}

// ---------------------------------------------------------------------------
// test
// ---------------------------------------------------------------------------

/// `quota test --spec FILE [--fixture FILE] [--http-status N]` — what a spec
/// makes of a response. With a fixture nothing leaves the machine; without
/// one the provider is asked for real, so a spec can be tried in place.
pub(crate) fn cmd_quota_test(
    spec_path: &Path,
    fixture: Option<&Path>,
    http_status: u16,
    colour: bool,
    out: Output,
) -> Result<i32> {
    let text = std::fs::read_to_string(spec_path)
        .with_context(|| format!("reading {}", spec_path.display()))?;
    let name = spec_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("spec");
    let spec = Spec::parse(&text, name)?;
    let cfg = Config::load()?;
    let body = match fixture {
        Some(path) => Some(
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        ),
        None => None,
    };

    let snap = source::test(&spec, http_status, body.as_deref(), &cfg);
    out.emit(&snap, || {
        let template = template_for(&cfg, "detail", None).expect("detail is a known format");
        println!("{}", fmt::render(&template, &snap, now_ms(), colour));
        for warning in &snap.warnings {
            println!("  ⚠ {warning}");
        }
    });
    Ok(snap.level.exit_code())
}

// ---------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------

/// One doctor result, already rendered for both output modes.
struct DoctorOutcome {
    payload: serde_json::Value,
    human: Vec<String>,
    ok: bool,
}

impl DoctorOutcome {
    fn print(&self) {
        for line in &self.human {
            println!("{line}");
        }
    }
}

/// `quota doctor SOURCE [--fixture FILE --http-status N]`, or `--all` to
/// audit every configured source. Exit 0 when all checks pass, 1 otherwise.
pub(crate) fn cmd_quota_doctor(
    query: Option<&str>,
    all: bool,
    fixture: Option<&Path>,
    http_status: u16,
    out: Output,
) -> Result<i32> {
    if all && fixture.is_some() {
        bail!("--all cannot be combined with --fixture");
    }
    let cfg = Config::load()?;
    let config_path = config::config_path()?;
    if all {
        let sources = source::load(&cfg, &config_path)?;
        let mut outcomes = Vec::new();
        for src in &sources {
            let outcome = match src {
                Source::Spec(spec) => {
                    let origin = match &spec.defined_in {
                        Some(path) => format!("file {}", path.display()),
                        None => "built into this mdrv-oc".to_owned(),
                    };
                    match doctor_spec(spec, &origin, None, http_status) {
                        Ok(outcome) => outcome,
                        Err(e) => failed_spec(spec, &origin, &e.to_string()),
                    }
                }
                Source::Command(plugin) => doctor_command(plugin, &cfg, &config_path),
            };
            outcomes.push(outcome);
        }
        let ok = outcomes.iter().all(|o| o.ok);
        let payloads: Vec<&serde_json::Value> = outcomes.iter().map(|o| &o.payload).collect();
        out.emit(&payloads, || {
            for (i, outcome) in outcomes.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                outcome.print();
            }
        });
        return Ok(if ok { 0 } else { 1 });
    }
    let query =
        query.ok_or_else(|| anyhow!("pass a SOURCE, or --all to audit every configured source"))?;
    let (spec, origin) = resolve_spec(&cfg, &config_path, query)?;
    let outcome = doctor_spec(&spec, &origin, fixture, http_status)?;
    out.emit(&outcome.payload, || outcome.print());
    Ok(if outcome.ok { 0 } else { 1 })
}

/// A spec that could not even be fetched (missing credential, network
/// error) still gets a report row in `--all`.
fn failed_spec(spec: &Spec, origin: &str, message: &str) -> DoctorOutcome {
    let payload = json!({
        "kind": "spec",
        "spec": {
            "id": spec.id,
            "label": spec.label,
            "defined_in": origin,
            "interval_secs": spec.interval_secs,
        },
        "request": {
            "method": spec.request.method,
            "url": spec.request.url,
            "timeout_secs": spec.request.timeout_secs,
            "credential": null,
        },
        "http_status": null,
        "rows": [],
        "ok": false,
        "exhausted": false,
        "windows_read": 0,
        "message": message,
        "warnings": [],
    });
    let human = vec![
        format!("spec      {} ({}) — {}", spec.id, spec.label, origin),
        format!("verdict   failed — {message}"),
    ];
    DoctorOutcome {
        payload,
        human,
        ok: false,
    }
}

/// Audit one declarative spec against a fixture or a live fetch.
fn doctor_spec(
    spec: &Spec,
    origin: &str,
    fixture: Option<&Path>,
    http_status: u16,
) -> Result<DoctorOutcome> {
    let (status, body, credential_note) = if let Some(path) = fixture {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read the fixture {}", path.display()))?;
        (
            http_status,
            text,
            "fixture (no credential was read)".to_owned(),
        )
    } else {
        let found = oc::quota::credential::resolve(spec, true)?;
        let note = format!("{} (key kept secret)", found.origin);
        let request = source::request_for(spec, found.key.expose())
            .map_err(|e| anyhow!("the spec could not build a request: {e}"))?;
        let response = oc::http::send(&request)?;
        (response.status, response.body, note)
    };

    let parsed_body: Option<serde_json::Value> = serde_json::from_str(&body).ok();
    let rows = parsed_body
        .as_ref()
        .map(|v| spec.audit(v, status))
        .unwrap_or_default();
    let verdict = spec.interpret(status, &body);
    let ok = verdict.is_ok();

    let payload = json!({
        "kind": "spec",
        "spec": {
            "id": spec.id,
            "label": spec.label,
            "defined_in": origin,
            "interval_secs": spec.interval_secs,
        },
        "request": {
            "method": spec.request.method,
            "url": spec.request.url,
            "timeout_secs": spec.request.timeout_secs,
            "credential": credential_note,
        },
        "http_status": status,
        "rows": rows,
        "ok": ok,
        "exhausted": verdict.as_ref().map(|p| p.exhausted).unwrap_or(false),
        "windows_read": verdict.as_ref().map(|p| p.windows.len()).unwrap_or(0),
        "message": verdict.as_ref().err().map(|f| f.message.clone()),
        "warnings": verdict.as_ref().map(|p| p.warnings.clone()).unwrap_or_default(),
    });
    let mut human = vec![
        format!("spec      {} ({}) — {}", spec.id, spec.label, origin),
        format!(
            "request   {} {} (timeout {}s)",
            spec.request.method, spec.request.url, spec.request.timeout_secs
        ),
        format!("credential {credential_note}"),
        format!("http      {status}"),
    ];
    if parsed_body.is_none() {
        human.push("body      not JSON — the audit has nothing to walk".to_owned());
    }
    human.push(format!(
        "audit     {} path(s) checked, {} failed",
        rows.len(),
        rows.iter().filter(|r| !r.ok).count()
    ));
    for row in &rows {
        let mark = if row.ok { "✓" } else { "✗" };
        human.push(format!(
            "  {mark} {:<24} {:<26} {}",
            row.what, row.path, row.note
        ));
    }
    match verdict {
        Ok(parsed) => {
            let exhausted = if parsed.exhausted {
                " · exhausted"
            } else {
                ""
            };
            human.push(format!(
                "verdict   ok — {} window(s) read{exhausted}",
                parsed.windows.len()
            ));
            for window in &parsed.windows {
                human.push(format!(
                    "  · {} {}{}",
                    window.name,
                    fmt::fmt_pct(window.used_pct),
                    window
                        .resets_at_ms
                        .map(|ms| format!(" · resets {}", fmt::fmt_clock(ms)))
                        .unwrap_or_default()
                ));
            }
            for warning in &parsed.warnings {
                human.push(format!("  ⚠ {warning}"));
            }
        }
        Err(failed) => {
            human.push(format!("verdict   failed — {}", failed.message));
        }
    }
    Ok(DoctorOutcome { payload, human, ok })
}

/// Audit a command plugin by running it and checking that it produced a
/// usable snapshot.
fn doctor_command(
    plugin: &source::CommandSource,
    cfg: &Config,
    config_path: &Path,
) -> DoctorOutcome {
    let src = Source::Command(plugin.clone());
    let snap = source::fetch(&src, cfg, true).snap;
    let ok = snap.error.is_none();
    let payload = json!({
        "kind": "command",
        "source": {
            "id": plugin.id,
            "label": plugin.label,
            "defined_in": config_path.display().to_string(),
            "interval_secs": interval_of(&src, cfg),
        },
        "ok": ok,
        "windows_read": snap.windows.len(),
        "windows": snap.windows,
        "message": snap.error,
        "warnings": snap.warnings,
    });
    let mut human = vec![
        format!(
            "source    {} ({}) — command plugin in {}",
            plugin.id,
            plugin.label,
            config_path.display()
        ),
        format!("windows   {}", snap.windows.len()),
    ];
    if let Some(error) = &snap.error {
        human.push(format!("verdict   failed — {error}"));
    } else {
        human.push(format!(
            "verdict   ok — {} window(s) read",
            snap.windows.len()
        ));
    }
    for window in &snap.windows {
        human.push(format!(
            "  · {} {}",
            window.name,
            fmt::fmt_pct(window.used_pct)
        ));
    }
    for warning in &snap.warnings {
        human.push(format!("  ⚠ {warning}"));
    }
    DoctorOutcome { payload, human, ok }
}

/// What `SOURCE` means: a configured source id/alias/prefix, else a path
/// to a spec file. Returns the spec and where it came from.
fn resolve_spec(cfg: &Config, config_path: &Path, query: &str) -> Result<(Spec, String)> {
    let sources = source::load(cfg, config_path)?;
    if let Ok(selected) = source::select(&sources, &[query.to_owned()]) {
        return match selected.first() {
            Some(Source::Spec(spec)) => {
                let origin = match &spec.defined_in {
                    Some(path) => format!("file {}", path.display()),
                    None => "built into this mdrv-oc".to_owned(),
                };
                Ok((spec.as_ref().clone(), origin))
            }
            Some(_) => bail!("{query} is a command plugin — a doctor needs a declarative spec"),
            None => bail!("{query} matched nothing"),
        };
    }
    let path = Path::new(query);
    let text = std::fs::read_to_string(path).with_context(|| {
        format!("no provider matches {query:?} and {query} is not a readable spec file")
    })?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(query);
    let spec = Spec::parse(&text, stem)?;
    Ok((spec, format!("file {}", path.display())))
}

// ===========================================================================
// spec new
// ---------------------------------------------------------------------------

/// Write a starting spec for a new provider under `quota.d/`. The file
/// parses as it is; the work left is pointing the window at the real
/// response, with `quota spec doctor` as the checklist.
pub(crate) fn cmd_quota_spec_new(
    id: &str,
    url: &str,
    label: Option<&str>,
    force: bool,
    out: Output,
) -> Result<()> {
    let valid = !id.is_empty()
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        bail!("provider ids are lowercase letters, digits and dashes, got {id:?}");
    }
    let cfg = Config::load()?;
    let dir = cfg.spec_dir(&config::config_path()?);
    let path = dir.join(format!("{id}.toml"));
    if path.exists() && !force {
        bail!(
            "{} already exists — delete it or pass --force to overwrite it",
            path.display()
        );
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        &path,
        oc::quota::spec::template(id, label.unwrap_or(id), url),
    )?;
    out.emit(
        &json!({ "id": id, "path": path }),
        || {
            println!("wrote {}", path.display());
            println!(
                "next: save a response — curl -s -H \"Authorization: Bearer $KEY\" {url} > response.json"
            );
            println!(
                "      point the window at it, then: mdrv-oc quota spec doctor {id} --fixture response.json"
            );
        },
    );
    Ok(())
}
