// ---------------------------------------------------------------------------
// commands/quota.rs — the `mdrv-oc quota` family: ask the providers now
// (`check`), show the stored readings (`status`), list what is in effect
// (`list`), and try a spec against a recorded response (`test`).
//
// Handlers stay free of clap and return the process exit code: 0 ok,
// 3 warn, 4 stop, 5 unknown (see `quota::snapshot::Level::exit_code`).
// ---------------------------------------------------------------------------

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};

use mdrv_oc as oc;
use mdrv_oc::config::{self, Config};
use mdrv_oc::quota::format as fmt;
use mdrv_oc::quota::snapshot::{QuotaSnapshot, Store};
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
    format_name: &str,
    custom_template: Option<&str>,
    colour: bool,
    out: Output,
) -> Result<i32> {
    let cfg = Config::load()?;
    let selected = selected_sources(&cfg, providers)?;
    let snapshots = source::refresh(&selected, &cfg, true)?;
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
        let store = Store::load()?;
        let due: Vec<Source> = selected
            .iter()
            .filter(|src| older_than(&store, src, max_age_secs, &cfg, now))
            .cloned()
            .collect();
        if !due.is_empty() {
            source::refresh(&due, &cfg, true)?;
        }
    }

    // Everything in selection order, straight from the store; a provider
    // that was never read renders as an empty `unknown` snapshot.
    let store = Store::load()?;
    let snapshots: Vec<QuotaSnapshot> = selected
        .iter()
        .map(|src| match store.providers.get(src.id()) {
            Some(snap) => {
                let mut snap = snap.clone();
                snap.stale = snap.is_stale(interval_of(src, &cfg), now);
                snap
            }
            None => QuotaSnapshot::empty(src.id(), src.label()),
        })
        .collect();
    render_snapshots(&snapshots, &cfg, format_name, custom_template, colour, out)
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

/// `quota doctor SOURCE [--fixture FILE --http-status N]` — audit a spec
/// against a live fetch (or a recorded response) path by path. Exit 0 when
/// the response fills the spec, 1 when it does not.
pub(crate) fn cmd_quota_doctor(
    query: &str,
    fixture: Option<&Path>,
    http_status: u16,
    out: Output,
) -> Result<i32> {
    let cfg = Config::load()?;
    let config_path = config::config_path()?;
    let (spec, origin) = resolve_spec(&cfg, &config_path, query)?;

    let (status, body, credential_note) = if let Some(path) = fixture {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read the fixture {}", path.display()))?;
        (
            http_status,
            text,
            "fixture (no credential was read)".to_owned(),
        )
    } else {
        let found = oc::quota::credential::resolve(&spec, true)?;
        let note = format!("{} (key kept secret)", found.origin);
        let request = source::request_for(&spec, found.key.expose())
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
    out.emit(&payload, || {
        println!("spec      {} ({}) — {}", spec.id, spec.label, origin);
        println!(
            "request   {} {} (timeout {}s)",
            spec.request.method, spec.request.url, spec.request.timeout_secs
        );
        println!("credential {credential_note}");
        println!("http      {status}");
        if parsed_body.is_none() {
            println!("body      not JSON — the audit has nothing to walk");
        }
        println!(
            "audit     {} path(s) checked, {} failed",
            rows.len(),
            rows.iter().filter(|r| !r.ok).count()
        );
        for row in &rows {
            let mark = if row.ok { "✓" } else { "✗" };
            println!("  {mark} {:<24} {:<26} {}", row.what, row.path, row.note);
        }
        match verdict {
            Ok(parsed) => {
                let exhausted = if parsed.exhausted {
                    " · exhausted"
                } else {
                    ""
                };
                println!(
                    "verdict   ok — {} window(s) read{exhausted}",
                    parsed.windows.len()
                );
                for window in &parsed.windows {
                    println!(
                        "  · {} {}{}",
                        window.name,
                        fmt::fmt_pct(window.used_pct),
                        window
                            .resets_at_ms
                            .map(|ms| format!(" · resets {}", fmt::fmt_clock(ms)))
                            .unwrap_or_default()
                    );
                }
                for warning in &parsed.warnings {
                    println!("  ⚠ {warning}");
                }
            }
            Err(failed) => {
                println!("verdict   failed — {}", failed.message);
            }
        }
    });
    Ok(if ok { 0 } else { 1 })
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
