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

use mdrv_oc::config::{self, Config};
use mdrv_oc::quota::format as fmt;
use mdrv_oc::quota::snapshot::{QuotaSnapshot, Store};
use mdrv_oc::quota::source::{self, Source};
use mdrv_oc::quota::spec::{Credential, Spec};
use mdrv_oc::schedule::now_ms;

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
