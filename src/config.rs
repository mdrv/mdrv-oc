// ===========================================================================
// config.rs — mdrv-oc's own configuration file.
//
//   ~/.config/mdrv-oc/config.toml       ($XDG_CONFIG_HOME; $MDRV_OC_CONFIG
//                                        points somewhere else)
//
// Every setting has a default, so the file is optional. It is TOML and is
// edited through `toml_edit`, which re-writes a document while keeping its
// comments, key order and layout: a hand edit, `mdrv-oc config set`, the
// Nushell console and a GUI can all touch the same file in turn without one
// of them flattening the others' work.
//
// Unknown keys are rejected on purpose — a typo such as `warn_prc` fails
// loudly instead of being ignored until a quota runs dry.
//
// Layout:
//   [quota]                 interval_secs, warn_pct, stop_pct, spec_dir
//   [quota.format]          text templates: line, detail, warn, stop, resume
//   [quota.providers.<id>]  per-provider overrides, `enabled = false`
//   [quota.commands.<id>]   command plugins (a program printing a snapshot)
// ===========================================================================

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value};

use crate::error::{Error, Result};

/// Default minimum seconds between two fetches of one source.
pub const DEFAULT_INTERVAL_SECS: u64 = 60;
/// Default used-percent at which a snapshot becomes `warn` and `stop`.
pub const DEFAULT_WARN_PCT: f64 = 97.0;
pub const DEFAULT_STOP_PCT: f64 = 99.0;

/// The whole configuration file. Only `[quota]` exists today; the shape is
/// ready for more sections.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub quota: QuotaConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaConfig {
    /// Minimum seconds between two fetches of one source.
    pub interval_secs: u64,
    /// Used percent at which a source reports `warn`.
    pub warn_pct: f64,
    /// Used percent at which a source reports `stop`.
    pub stop_pct: f64,
    /// Optional time-based thresholds: warn or stop when fewer than this
    /// many minutes remain at the current burn rate. Per-provider
    /// overrides live in `[quota.providers.<id>]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warn_minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_minutes: Option<f64>,
    /// Directory with extra `*.toml` source specs. Default: `quota.d` next
    /// to the config file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_dir: Option<PathBuf>,
    /// Text templates, by name.
    pub format: Format,
    /// The guard: warn running agents before the quota is up, interrupt at
    /// stop, hold scheduled prompts aimed at an exhausted provider.
    pub guard: GuardConfig,
    /// Session routing: when a provider crosses a threshold, move its
    /// running sessions to another provider's model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteRule>,
    /// Per-source settings, keyed by source id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderSettings>,
    /// Command plugins, keyed by the provider id they report for.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub commands: BTreeMap<String, CommandPlugin>,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            interval_secs: DEFAULT_INTERVAL_SECS,
            warn_pct: DEFAULT_WARN_PCT,
            stop_pct: DEFAULT_STOP_PCT,
            warn_minutes: None,
            stop_minutes: None,
            spec_dir: None,
            format: Format::default(),
            guard: GuardConfig::default(),
            routes: Vec::new(),
            providers: BTreeMap::new(),
            commands: BTreeMap::new(),
        }
    }
}

impl QuotaConfig {
    /// Thresholds in force for one source: the defaults, overridden by
    /// `[quota.providers.<id>]` when present.
    pub fn thresholds(&self, id: &str) -> Thresholds {
        let over = self.providers.get(id);
        Thresholds {
            warn_pct: over.and_then(|p| p.warn_pct).unwrap_or(self.warn_pct),
            stop_pct: over.and_then(|p| p.stop_pct).unwrap_or(self.stop_pct),
            warn_minutes: over.and_then(|p| p.warn_minutes).or(self.warn_minutes),
            stop_minutes: over.and_then(|p| p.stop_minutes).or(self.stop_minutes),
        }
    }

    /// Fetch interval for one source: `[quota.commands.<id>]` or
    /// `[quota.providers.<id>]`, else the `[quota]` default.
    pub fn interval_secs(&self, id: &str) -> u64 {
        self.interval_secs_or(id, None)
    }

    /// The same, with the source's own cadence (`interval_secs` in the spec
    /// or the `[quota.commands.*]` entry) as the middle layer: config
    /// override, then the source, then the `[quota]` default.
    pub fn interval_secs_or(&self, id: &str, base: Option<u64>) -> u64 {
        self.commands
            .get(id)
            .and_then(|c| c.interval_secs)
            .or_else(|| self.providers.get(id).and_then(|p| p.interval_secs))
            .or(base)
            .unwrap_or(self.interval_secs)
    }
}

/// `[quota.routes]` — move a session to another provider's model when
/// its current provider crosses a threshold, e.g.
///
/// ```toml
/// [[quota.routes]]
/// from = "zai-coding-plan"          # canonical id or alias
/// at = "warn"                       # "warn" (default) or "stop"
/// model = "zaleris/deepseek-v4.1-flash-1214"  # target PROVIDER/MODEL
///
/// # Just one session (by id, or by a piece of its title) — tried
/// # before the global rules, and only for that session:
/// [[quota.routes]]
/// from = "zai-coding-plan"
/// title = "mdrv-oc"                 # or session = "ses_…"
/// model = "openkodo/deepseek-v4.1-flash-1017"
/// ```
///
/// The guard switches the session's model (`POST /api/session/{id}/model`)
/// once per window cycle and tells the agent where it now runs. A target
/// whose provider already reads warn or stop is skipped, so a chain
/// `zai → zaleris → openkodo` is three rules and walks itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRule {
    /// Provider (canonical id or alias) whose exhaustion triggers the move.
    pub from: String,
    /// Fire at the warn threshold (default) or only at stop.
    #[serde(default)]
    pub at: RouteAt,
    /// Target model as `PROVIDER/MODEL`.
    pub model: String,
    /// Only for the session with this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Only for sessions whose title contains this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The threshold a route fires at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteAt {
    /// Switch as soon as the provider reads at or above warn_pct.
    #[default]
    Warn,
    /// Switch only when the provider is exhausted (stop_pct).
    Stop,
}

impl RouteRule {
    /// The target as (provider, model), splitting on the first `/`.
    pub fn target(&self) -> Option<(String, String)> {
        let (provider, model) = self.model.split_once('/')?;
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some((provider.to_owned(), model.to_owned()))
    }

    /// True for a rule that names a session (`session` or `title`).
    pub fn scoped(&self) -> bool {
        self.session.is_some() || self.title.is_some()
    }

    /// Whether this rule is for this session. Global rules are for every
    /// session; a scoped one needs the id to match exactly, or the title
    /// to contain the rule's text.
    pub fn matches_session(&self, id: &str, title: Option<&str>) -> bool {
        match (&self.session, &self.title) {
            (Some(wanted), _) => wanted == id,
            (None, Some(needle)) => title.is_some_and(|t| t.contains(needle.as_str())),
            (None, None) => true,
        }
    }
}

/// `[quota.guard]` — the daemon watches the readings and acts on running
/// sessions: warn at `warn_pct` (steered synthetic message), interrupt at
/// `stop_pct`, hold scheduled prompts aimed at an exhausted provider, and
/// move sessions to another provider via `[[quota.routes]]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuardConfig {
    /// Run the guard on every daemon tick. Default on.
    pub enabled: bool,
    /// How subagent sessions (rows with a `parentID`) are treated.
    pub subagents: Subagents,
    /// Keep scheduled prompts pending while their target provider is at
    /// stop, instead of delivering into an agent that cannot work.
    pub hold_scheduled: bool,
    /// Continue a session the guard stopped, one second after the
    /// exhausted window's reset time, without waiting for a fresh
    /// reading to drop under warn_pct. Default on. The message comes
    /// from `resume_message` (or `[quota.format] resume`, or the
    /// built-in default).
    pub resume_at_reset: bool,
    /// The text sent to a resumed session, e.g.
    /// "quota reset — you may continue where you left off".
    /// Placeholders: {label} {pct} {reset_in} …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_message: Option<String>,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            subagents: Subagents::default(),
            hold_scheduled: true,
            resume_at_reset: true,
            resume_message: None,
        }
    }
}

/// `[quota.guard] subagents` — subagent sessions cannot re-plan their work,
/// so by default they get warnings but are never interrupted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Subagents {
    /// Warnings reach subagents; interrupts do not.
    #[default]
    Warn,
    /// Full treatment: warnings and interrupts.
    Interrupt,
    /// Subagents are not touched at all.
    Ignore,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Thresholds {
    pub warn_pct: f64,
    pub stop_pct: f64,
    /// Warn when fewer than this many minutes remain at the current burn
    /// rate; off when None.
    pub warn_minutes: Option<f64>,
    /// Stop when fewer than this many minutes remain; off when None.
    pub stop_minutes: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSettings {
    /// `false` leaves a built-in source out (no fetch, no display).
    pub enabled: Option<bool>,
    pub interval_secs: Option<u64>,
    pub warn_pct: Option<f64>,
    pub stop_pct: Option<f64>,
    /// Time-based overrides, see `[quota] warn_minutes` / `stop_minutes`.
    pub warn_minutes: Option<f64>,
    pub stop_minutes: Option<f64>,
}

/// A command plugin: any program that prints one quota snapshot as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandPlugin {
    /// Short label for the `line`/`detail` templates; defaults to the id.
    pub label: Option<String>,
    /// The command line to run, e.g. `["bun", "~/quota-plugins/kiro.ts"]`.
    pub command: Vec<String>,
    pub interval_secs: Option<u64>,
}

/// Template overrides. Names not listed keep their built-in text (see
/// `quota::format`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Format {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// Sent when the guard moves a session to another provider
    /// (`[[quota.routes]]`). `{target}` holds `PROVIDER/MODEL`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

impl Format {
    pub fn get(&self, name: &str) -> Option<&str> {
        match name {
            "line" => self.line.as_deref(),
            "detail" => self.detail.as_deref(),
            "warn" => self.warn.as_deref(),
            "stop" => self.stop.as_deref(),
            "resume" => self.resume.as_deref(),
            "route" => self.route.as_deref(),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

impl Config {
    /// Load the default config file. A missing file is the all-defaults
    /// config, not an error.
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(Error::Io(e)),
        };
        Self::parse(&text, path)
    }

    /// Parse TOML text as a config file. `path` is only used in messages.
    pub fn parse(text: &str, path: &Path) -> Result<Self> {
        let cfg: Config =
            toml_edit::de::from_str(text).map_err(|e| config_error(path, &e.to_string()))?;
        cfg.validate(path)?;
        Ok(cfg)
    }

    /// Directory the extra `*.toml` source specs are read from: the
    /// configured one, else `quota.d` beside the config file.
    pub fn spec_dir(&self, config_path: &Path) -> PathBuf {
        match &self.quota.spec_dir {
            Some(dir) => crate::pathutil::expand_home(&dir.to_string_lossy()),
            None => config_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("quota.d"),
        }
    }

    fn validate(&self, path: &Path) -> Result<()> {
        let q = &self.quota;
        if q.interval_secs == 0 {
            return Err(config_error(path, "quota.interval_secs must be at least 1"));
        }
        check_thresholds(path, "quota", q.warn_pct, q.stop_pct)?;
        check_minutes(path, "quota", q.warn_minutes, q.stop_minutes)?;
        for (id, p) in &q.providers {
            check_thresholds(
                path,
                &format!("quota.providers.{id}"),
                p.warn_pct.unwrap_or(q.warn_pct),
                p.stop_pct.unwrap_or(q.stop_pct),
            )?;
            check_minutes(
                path,
                &format!("quota.providers.{id}"),
                p.warn_minutes.or(q.warn_minutes),
                p.stop_minutes.or(q.stop_minutes),
            )?;
        }
        for (id, c) in &q.commands {
            if c.command.is_empty() {
                return Err(config_error(
                    path,
                    &format!("quota.commands.{id}.command must name a program"),
                ));
            }
        }
        for (i, rule) in q.routes.iter().enumerate() {
            let section = format!("quota.routes[{i}]");
            if rule.from.trim().is_empty() {
                return Err(config_error(
                    path,
                    &format!("{section}: from must name a provider"),
                ));
            }
            if rule.target().is_none() {
                return Err(config_error(
                    path,
                    &format!(
                        "{section}: model must be PROVIDER/MODEL, got {:?}",
                        rule.model
                    ),
                ));
            }
            if rule.session.is_some() && rule.title.is_some() {
                return Err(config_error(
                    path,
                    &format!("{section}: a route matches either session or title, not both"),
                ));
            }
            if rule.session.as_deref().is_some_and(str::is_empty)
                || rule.title.as_deref().is_some_and(str::is_empty)
            {
                return Err(config_error(
                    path,
                    &format!("{section}: session and title must not be empty"),
                ));
            }
        }
        Ok(())
    }
}

fn check_thresholds(path: &Path, section: &str, warn_pct: f64, stop_pct: f64) -> Result<()> {
    if !(0.0..=100.0).contains(&warn_pct) || !(0.0..=100.0).contains(&stop_pct) {
        return Err(config_error(
            path,
            &format!("{section}: warn_pct and stop_pct must be between 0 and 100"),
        ));
    }
    if stop_pct <= warn_pct {
        return Err(config_error(
            path,
            &format!("{section}: stop_pct must be greater than warn_pct"),
        ));
    }
    Ok(())
}

fn check_minutes(path: &Path, section: &str, warn: Option<f64>, stop: Option<f64>) -> Result<()> {
    for (name, value) in [("warn_minutes", warn), ("stop_minutes", stop)] {
        if value.is_some_and(|m| m <= 0.0) {
            return Err(config_error(
                path,
                &format!("{section}: {name} must be greater than 0"),
            ));
        }
    }
    if let (Some(w), Some(s)) = (warn, stop)
        && s >= w
    {
        return Err(config_error(
            path,
            &format!("{section}: stop_minutes must be less than warn_minutes"),
        ));
    }
    Ok(())
}

/// `$MDRV_OC_CONFIG`, else `$XDG_CONFIG_HOME/mdrv-oc/config.toml`, else
/// `~/.config/mdrv-oc/config.toml`.
pub fn config_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("MDRV_OC_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            crate::pathutil::home_dir()
                .map(PathBuf::from)
                .map(|h| h.join(".config"))
        })
        .ok_or_else(|| {
            config_error(
                Path::new("config.toml"),
                "neither $XDG_CONFIG_HOME nor $HOME/$USERPROFILE is set",
            )
        })?;
    Ok(base.join("mdrv-oc").join("config.toml"))
}

fn config_error(path: &Path, detail: &str) -> Error {
    Error::Config {
        path: path.display().to_string(),
        detail: detail.trim_end().to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Editing (through toml_edit, so comments and layout survive)
// ---------------------------------------------------------------------------

/// Set `KEY` to `VALUE` in the config file, creating the file and any
/// missing tables. `KEY` is a dotted path (`quota.guard.enabled` style);
/// `VALUE` uses TOML value syntax: `97`, `true`, `"text"`, `[1, 2]`,
/// `{ a = 1 }`. The result is validated as a whole before it is written.
pub fn set_value(path: &Path, key: &str, value: &str) -> Result<()> {
    let parts = split_key(key)?;
    let (last, parents) = parts.split_last().expect("split_key returns non-empty");
    let mut doc = load_document(path)?;
    let value = parse_value(value)?;
    match leaf_mut(&mut doc, parents, path)? {
        Leaf::Table(t) => {
            t.insert(last, Item::Value(value));
        }
        Leaf::Inline(t) => {
            t.insert(*last, value);
            // New entries carry no spacing of their own; normalise the table.
            t.fmt();
        }
    }
    Config::parse(&doc.to_string(), path)?;
    write_document(path, &doc)
}

/// Remove `KEY`. Removing a key that is not there is a no-op.
pub fn unset_value(path: &Path, key: &str) -> Result<()> {
    let parts = split_key(key)?;
    let (last, parents) = parts.split_last().expect("split_key returns non-empty");
    let mut doc = load_document(path)?;
    let existed = match leaf_mut(&mut doc, parents, path)? {
        Leaf::Table(t) => t.remove(last).is_some(),
        Leaf::Inline(t) => t.remove(last).is_some(),
    };
    if existed {
        write_document(path, &doc)?;
    }
    Ok(())
}

/// The value at a dotted `KEY`, as JSON; `None` when the key is absent.
pub fn get_value(path: &Path, key: &str) -> Result<Option<serde_json::Value>> {
    let doc = load_document(path)?;
    let mut value = toml_edit::de::from_document::<serde_json::Value>(doc)
        .map_err(|e| config_error(path, &e.to_string()))?;
    for seg in split_key(key)? {
        value = match value {
            serde_json::Value::Object(map) => match map.into_iter().find(|(k, _)| k == seg) {
                Some((_, inner)) => inner,
                None => return Ok(None),
            },
            _ => {
                return Err(config_error(
                    path,
                    &format!("{seg:?} is not inside a table"),
                ));
            }
        };
    }
    Ok(Some(value))
}

fn split_key(key: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = key.split('.').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(Error::InvalidInput {
            msg: format!("KEY must be a dotted path such as quota.interval_secs, got {key:?}"),
        });
    }
    Ok(parts)
}

/// Read the file as a document; a missing file is an empty document.
fn load_document(path: &Path) -> Result<DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DocumentMut::new()),
        Err(e) => return Err(Error::Io(e)),
    };
    let doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| config_error(path, &e.to_string()))?;
    Ok(doc)
}

fn write_document(path: &Path, doc: &DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Parse `VALUE` with TOML value syntax by handing it to the real parser.
fn parse_value(raw: &str) -> Result<Value> {
    let doc: DocumentMut = format!("v = {raw}")
        .parse()
        .map_err(|e| Error::InvalidInput {
            msg: format!("VALUE is not a TOML value ({e})"),
        })?;
    match doc.get("v") {
        Some(Item::Value(v)) => Ok(v.clone()),
        _ => Err(Error::InvalidInput {
            msg: "VALUE is not a TOML value".into(),
        }),
    }
}

/// The table a leaf key goes into.
enum Leaf<'a> {
    Table(&'a mut Table),
    Inline(&'a mut InlineTable),
}

/// Walk `parents` from the document root, creating missing tables. Inline
/// tables on the way stay inline (`guard = { enabled = true }`), so the
/// shape a hand wrote is kept; any other value on the way is an error.
fn leaf_mut<'a>(doc: &'a mut DocumentMut, parents: &[&str], path: &Path) -> Result<Leaf<'a>> {
    // A table created here is implicit: it prints no header until it gets a
    // value of its own, so no empty `[quota.providers]` line appears.
    fn new_table() -> Table {
        let mut table = Table::new();
        table.set_implicit(true);
        table
    }
    let mut current = Leaf::Table(doc.as_table_mut());
    for seg in parents {
        current = match current {
            Leaf::Table(table) => {
                if !table.contains_key(seg) {
                    table.insert(seg, Item::Table(new_table()));
                }
                match table.get_mut(seg) {
                    Some(Item::Table(t)) => Leaf::Table(t),
                    Some(Item::Value(v)) if v.is_inline_table() => {
                        Leaf::Inline(v.as_inline_table_mut().expect("is_inline_table"))
                    }
                    _ => return Err(config_error(path, &format!("{seg:?} is not a table"))),
                }
            }
            Leaf::Inline(table) => {
                if table.get_mut(seg).is_none() {
                    table.insert(*seg, Value::InlineTable(InlineTable::new()));
                    table.fmt();
                }
                match table.get_mut(seg) {
                    Some(Value::InlineTable(t)) => Leaf::Inline(t),
                    _ => return Err(config_error(path, &format!("{seg:?} is not a table"))),
                }
            }
        };
    }
    Ok(current)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdrv-oc-config-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_is_the_default_config() {
        let dir = tmp("missing");
        let cfg = Config::load_from(&dir.join("nowhere.toml")).unwrap();
        assert_eq!(cfg.quota.interval_secs, 60);
        assert_eq!(cfg.quota.warn_pct, 97.0);
        assert_eq!(cfg.quota.stop_pct, 99.0);
        assert!(cfg.quota.providers.is_empty());
    }

    #[test]
    fn full_example_parses_and_overrides_apply() {
        let text = r#"
# hand-written, with a comment that must survive
[quota]
interval_secs = 120
warn_pct = 90
stop_pct = 98.5

[quota.format]
line = "{label} {status}"

[quota.providers.zai-coding-plan]
warn_pct = 80

[quota.commands.kiro]
command = ["bun", "~/kiro.ts"]
interval_secs = 300
"#;
        let cfg = Config::parse(text, Path::new("config.toml")).unwrap();
        assert_eq!(cfg.quota.interval_secs, 120);
        assert_eq!(cfg.quota.format.line.as_deref(), Some("{label} {status}"));
        assert_eq!(
            cfg.quota.thresholds("zai-coding-plan"),
            Thresholds {
                warn_pct: 80.0,
                stop_pct: 98.5,
                ..Default::default()
            }
        );
        assert_eq!(
            cfg.quota.thresholds("zaleris"),
            Thresholds {
                warn_pct: 90.0,
                stop_pct: 98.5,
                ..Default::default()
            }
        );
        assert_eq!(cfg.quota.interval_secs("kiro"), 300);
        assert_eq!(cfg.quota.interval_secs("zaleris"), 120);
    }

    #[test]
    fn unknown_and_invalid_values_are_rejected() {
        let path = Path::new("config.toml");
        let err = Config::parse("[quota]\nwarn_prc = 90\n", path).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `warn_prc`"),
            "{err}"
        );

        let err = Config::parse("[quota]\nwarn_pct = 99\nstop_pct = 97\n", path).unwrap_err();
        assert!(
            err.to_string()
                .contains("stop_pct must be greater than warn_pct"),
            "{err}"
        );

        let err = Config::parse("[quota]\ninterval_secs = 0\n", path).unwrap_err();
        assert!(
            err.to_string().contains("interval_secs must be at least 1"),
            "{err}"
        );

        let err = Config::parse("[quota.commands.kiro]\ncommand = []\n", path).unwrap_err();
        assert!(
            err.to_string().contains("command must name a program"),
            "{err}"
        );
    }

    #[test]
    fn set_creates_the_file_and_missing_tables() {
        let path = tmp("set-new").join("config.toml");
        set_value(&path, "quota.interval_secs", "120").unwrap();
        set_value(&path, "quota.providers.zaleris.warn_pct", "80").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "[quota]\ninterval_secs = 120\n\n[quota.providers.zaleris]\nwarn_pct = 80\n"
        );
        assert_eq!(
            Config::load_from(&path)
                .unwrap()
                .quota
                .thresholds("zaleris")
                .warn_pct,
            80.0
        );
    }

    #[test]
    fn set_keeps_comments_and_layout_and_edits_inline_tables() {
        let path = tmp("set-keep").join("config.toml");
        std::fs::write(
            &path,
            "# my settings\n[quota]\ninterval_secs = 90 # fetch less often\nwarn_pct = 95\n",
        )
        .unwrap();
        set_value(&path, "quota.stop_pct", "99").unwrap();
        set_value(&path, "quota.format.line", "\"{label} {status}\"").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "# my settings\n[quota]\ninterval_secs = 90 # fetch less often\nwarn_pct = 95\nstop_pct = 99\n\n[quota.format]\nline = \"{label} {status}\"\n"
        );

        // An inline table on the path keeps its shape.
        std::fs::write(
            &path,
            "[quota]\nproviders = { zaleris = { enabled = false } }\n",
        )
        .unwrap();
        set_value(&path, "quota.providers.zaleris.warn_pct", "80").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("providers = { zaleris = { enabled = false, warn_pct = 80 } }"),
            "{text}"
        );
    }

    #[test]
    fn set_rejects_bad_keys_and_values_without_touching_the_file() {
        let path = tmp("set-bad").join("config.toml");
        std::fs::write(&path, "[quota]\ninterval_secs = 60\n").unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let err = set_value(&path, "quota.interval_secs", "sixty").unwrap_err();
        assert!(err.to_string().contains("not a TOML value"), "{err}");
        let err = set_value(&path, "quota.nope", "1").unwrap_err();
        assert!(err.to_string().contains("unknown field `nope`"), "{err}");
        let err = set_value(&path, "quota.interval_secs.extra", "1").unwrap_err();
        assert!(err.to_string().contains("is not a table"), "{err}");
        let err = set_value(&path, "quota..x", "1").unwrap_err();
        assert!(err.to_string().contains("dotted path"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn get_and_unset_round_trip() {
        let path = tmp("get-unset").join("config.toml");
        set_value(
            &path,
            "quota.commands.kiro.command",
            r#"["bun", "kiro.ts"]"#,
        )
        .unwrap();
        assert_eq!(
            get_value(&path, "quota.commands.kiro.command").unwrap(),
            Some(serde_json::json!(["bun", "kiro.ts"]))
        );
        assert_eq!(
            get_value(&path, "quota.commands").unwrap().unwrap()["kiro"]["command"],
            serde_json::json!(["bun", "kiro.ts"])
        );
        assert_eq!(get_value(&path, "quota.commands.nothing").unwrap(), None);
        assert_eq!(get_value(&path, "nothing.here").unwrap(), None);

        unset_value(&path, "quota.commands.kiro.command").unwrap();
        assert_eq!(
            get_value(&path, "quota.commands.kiro.command").unwrap(),
            None
        );
        unset_value(&path, "quota.commands.kiro.command").unwrap(); // no-op
    }

    #[test]
    fn serialization_round_trips_through_toml_and_json() {
        let cfg = Config::default();
        let toml = toml_edit::ser::to_string_pretty(&cfg).unwrap();
        assert!(toml.contains("[quota]"), "{toml}");
        assert_eq!(
            Config::parse(&toml, Path::new("x")).unwrap().quota.stop_pct,
            99.0
        );
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["quota"]["warn_pct"], 97.0);
    }

    #[test]
    fn route_rules_are_validated() {
        let path = Path::new("/nowhere/mdrv-oc/config.toml");
        let parse = |routes: &str| {
            Config::parse(&format!("[[quota.routes]]\n{routes}"), path).map_err(|e| e.to_string())
        };
        assert!(parse("from = \"zai\"\nmodel = \"zaleris/m\"\ntitle = \"dev\"").is_ok());
        let err = parse("from = \"zai\"\nmodel = \"no-slash\"").unwrap_err();
        assert!(
            err.contains("model must be PROVIDER/MODEL, got \"no-slash\""),
            "{err}"
        );
        let err = parse("from = \"\"\nmodel = \"a/b\"").unwrap_err();
        assert!(err.contains("from must name a provider"), "{err}");
        let err = parse("from = \"zai\"\nmodel = \"a/b\"\nsession = \"ses_1\"\ntitle = \"dev\"")
            .unwrap_err();
        assert!(err.contains("either session or title, not both"), "{err}");
        let err = parse("from = \"zai\"\nmodel = \"a/b\"\ntitle = \"\"").unwrap_err();
        assert!(err.contains("must not be empty"), "{err}");
    }

    #[test]
    fn minutes_thresholds_parse_and_are_checked() {
        let path = Path::new("/nowhere/mdrv-oc/config.toml");
        let cfg = Config::parse(
            "[quota]\nwarn_minutes = 20\nstop_minutes = 5\n\n[quota.providers.zaleris]\nstop_minutes = 8\n",
            path,
        )
        .unwrap();
        let t = cfg.quota.thresholds("zai");
        assert_eq!((t.warn_minutes, t.stop_minutes), (Some(20.0), Some(5.0)));
        let t = cfg.quota.thresholds("zaleris");
        assert_eq!((t.warn_minutes, t.stop_minutes), (Some(20.0), Some(8.0)));
        for (text, want) in [
            (
                "[quota]\nstop_minutes = 0\n",
                "quota: stop_minutes must be greater than 0",
            ),
            (
                "[quota]\nwarn_minutes = 5\nstop_minutes = 5\n",
                "quota: stop_minutes must be less than warn_minutes",
            ),
            (
                "[quota]\nstop_minutes = 5\n\n[quota.providers.kodo]\nwarn_minutes = 3\n",
                "quota.providers.kodo: stop_minutes must be less than warn_minutes",
            ),
        ] {
            assert_eq!(
                Config::parse(text, path).unwrap_err().to_string(),
                format!("{}: {want}", path.display())
            );
        }
    }
}
