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
//   [arbiter]               quota arbiter: providers, window limits, schedule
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
/// Default seconds a manual `/model` choice is respected by the arbiter.
pub const DEFAULT_MANUAL_COOLDOWN_SECS: u64 = 1800;
/// Default minimum seconds the arbiter stays with one provider.
pub const DEFAULT_MIN_STAY_SECS: u64 = 600;
/// Default used-percent below which the arbiter resumes normal order.
pub const DEFAULT_RESUME_PCT: f64 = 80.0;

/// `arbiter.default_max_pct`: the `max_pct` of a window the config names
/// no limit for.
pub const DEFAULT_SWITCH_PCT: f64 = 95.0;

/// `arbiter.min_eta_minutes`: a provider whose primary window is about to
/// run dry is not worth moving to.
pub const DEFAULT_MIN_ETA_MINUTES: f64 = 10.0;

/// `arbiter.agents`: the agents whose default model follows the pick.
pub const DEFAULT_AGENTS: [&str; 2] = ["build", "plan"];

/// `arbiter.probe_interval_secs`: probing is opt-in — `0` sends nothing,
/// and a held provider comes back when its mark expires by time. The
/// recommended setting is 300: one minimal request every 5 minutes.
pub const DEFAULT_PROBE_INTERVAL_SECS: u64 = 0;

/// The whole configuration file. `[quota]` and `[arbiter]` exist today; the
/// shape is ready for more sections.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub quota: QuotaConfig,
    pub arbiter: ArbiterConfig,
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
    /// Which windows the one-line badge shows, by name (`5h`, `7d`, …):
    /// the full list, primary included or not. Default: the primary plus
    /// whatever the spec marks `display = true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_windows: Option<Vec<String>>,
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
    /// Sent when the arbiter switches a session to the model it picked.
    /// `{from}`/`{to}` are `PROVIDER/MODEL`, `{reason}` the verdict that
    /// moved it, `{schedule}` the entry in force.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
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
            "switch" => self.switch.as_deref(),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// [arbiter]
// ---------------------------------------------------------------------------

/// The `[arbiter]` section — the quota-aware model arbiter (see
/// `docs/arbiter-design.md`). Disabled by default; every value is still
/// parsed and validated while disabled, so a typo fails loudly before the
/// arbiter is switched on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArbiterConfig {
    /// Run the arbiter on the daemon tick. Default off.
    pub enabled: bool,
    /// IANA time zone the schedule windows are read in, e.g.
    /// `"Asia/Jakarta"`. `None` uses the system local zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Seconds a manual `/model` choice is respected before the arbiter
    /// resumes.
    pub manual_cooldown_secs: u64,
    /// Minimum seconds the arbiter stays with one provider before
    /// reconsidering (no flapping).
    pub min_stay_secs: u64,
    /// Used percent below which the arbiter switches back to normal order.
    pub resume_pct: f64,
    /// `max_pct` for every window the config names no limit for — an
    /// unconfigured window is still never run into the ground.
    pub default_max_pct: f64,
    /// A provider whose primary window, at the current burn rate, is this
    /// close to full is left out as a target (sessions already there stay).
    /// `0` turns the rule off.
    pub min_eta_minutes: f64,
    /// Probe a provider that is marked down every this many seconds with
    /// one minimal request; a success clears the mark, so recovery is
    /// proven rather than assumed from the clock. `0` (default) sends
    /// nothing and marks expire by time.
    pub probe_interval_secs: u64,
    /// OpenCode agents whose default model follows the pick, so new
    /// sessions start on it. Empty disables that.
    pub agents: Vec<String>,
    /// Providers the arbiter may use, keyed by the quota provider id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ArbiterProvider>,
    /// Time windows, each with a provider order of its own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub schedule: Vec<ScheduleEntry>,
}

impl Default for ArbiterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timezone: None,
            manual_cooldown_secs: DEFAULT_MANUAL_COOLDOWN_SECS,
            min_stay_secs: DEFAULT_MIN_STAY_SECS,
            resume_pct: DEFAULT_RESUME_PCT,
            default_max_pct: DEFAULT_SWITCH_PCT,
            min_eta_minutes: DEFAULT_MIN_ETA_MINUTES,
            probe_interval_secs: DEFAULT_PROBE_INTERVAL_SECS,
            agents: DEFAULT_AGENTS.iter().map(|a| (*a).to_owned()).collect(),
            providers: BTreeMap::new(),
            schedule: Vec::new(),
        }
    }
}

/// `[arbiter.providers.<id>]` — one provider the arbiter may switch to.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArbiterProvider {
    /// `false` takes the provider out of the rotation without deleting the
    /// entry. Default: on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The OpenCode provider id sessions are switched to. Default: the
    /// map key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_provider: Option<String>,
    /// The model allowlist. Automatic switches and `[[quota.routes]]`
    /// targets may only use `default` tier models from it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelRule>,
    /// Usage window limits, keyed by window name (`5h`, `7d`, `daily`, …).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub windows: BTreeMap<String, WindowLimit>,
    /// Burn priority: while the named window is still mostly unspent and
    /// its reset is close, the arbiter picks this provider to use the
    /// quota up before it resets. Absent = never.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burn: Option<BurnRule>,
    /// How to prove a held provider is back. Absent inherits every
    /// default (a 1-token chat completion, the allowlist's default model,
    /// the endpoint OpenCode itself uses); `enabled = false` opts out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeCfg>,
}

/// `[arbiter.providers.<id>.burn]` — burn priority (use-it-or-lose-it).
/// Not the snapshot's burn-rate stat — that one measures how fast a window
/// fills; this rule spends a window down when its quota would otherwise
/// expire unused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BurnRule {
    /// The window to burn, by name (`5h`, `daily`, `7d`, `pass`, …) — one
    /// the source reports with a reset time.
    pub window: String,
    /// Prioritize while the window resets within this many hours.
    pub hours: f64,
    /// …and while the window is still under this much used, in percent.
    /// Strict: once the entry is made the rule holds until the window
    /// refreshes or the provider is spent hard.
    pub used_max_pct: f64,
}

/// `[arbiter.providers.<id>.probe]` — how to prove a held provider is
/// back with one minimal request. Probes run only while the provider is
/// marked down, and only when `[arbiter] probe_interval_secs` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeCfg {
    /// `chat` (default) posts a one-token completion — the honest test,
    /// a few tokens. `models` lists models: 0 tokens, proves the endpoint
    /// and the key, not inference.
    #[serde(default)]
    pub kind: ProbeKind,
    /// Which model to probe with; default: the allowlist's default-tier
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Where to send it; default: the provider's `baseURL` in the
    /// OpenCode config, else a known endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Turn probing off for this provider alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// What kind of request a probe sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeKind {
    /// A one-token chat completion: proves inference actually works.
    #[default]
    Chat,
    /// A `GET /models`: free, proves reachability and the key only.
    Models,
}

/// One entry of a provider's model allowlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRule {
    /// The OpenCode model id, e.g. `"glm-5.3-flash"`.
    pub id: String,
    /// `default` models may be switched to automatically; `flagship` is
    /// manual-only. Default: `default`.
    #[serde(default)]
    pub tier: ModelTier,
}

/// How the arbiter may use a model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    /// Automatic switching and `[[quota.routes]]` targets.
    #[default]
    Default,
    /// Manual choice only; the arbiter never picks it.
    Flagship,
}

/// `[arbiter.providers.<id>.windows.<name>]` — a limit on one usage
/// window: the arbiter treats a window at or over its limit as exhausted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowLimit {
    /// Used percent at which the window is exhausted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_pct: Option<f64>,
    /// Or: exhausted when less than this remains, e.g.
    /// `min_remaining = "0.50 usd"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_remaining: Option<Amount>,
    /// How the reading is compared: `pct` forces the used percent,
    /// `remaining` forces the remaining amount. `None` behaves as auto —
    /// the provider snapshot's own measure — so a schedule override that
    /// sets no `measure` does not reset the provider's one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure: Option<Measure>,
}

/// Which reading a window limit is compared against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Measure {
    /// Trust the provider snapshot's own measure.
    #[default]
    Auto,
    /// Compare the used percent.
    Pct,
    /// Compare the remaining amount.
    Remaining,
}

/// An amount of quota, written `"0.50 usd"` or `{ value = 0.5, unit = "usd" }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Amount {
    /// How much.
    pub value: f64,
    /// What it is counted in, lower-cased (`usd`, `coins`, …).
    pub unit: String,
}

impl Amount {
    /// Build an amount: the unit is trimmed and lower-cased; an empty unit
    /// and a negative or non-finite value are rejected. The error text is
    /// a `config_error` detail.
    fn checked(value: f64, unit: &str) -> std::result::Result<Self, String> {
        let unit = unit.trim().to_lowercase();
        if unit.is_empty() {
            return Err("unit must not be empty".into());
        }
        if !value.is_finite() {
            return Err("value must be finite".into());
        }
        if value < 0.0 {
            return Err("value must not be negative".into());
        }
        Ok(Self { value, unit })
    }
}

/// `<value> <unit>`, e.g. `0.5 usd`.
impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.value, self.unit)
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// Reads `"0.50 usd"` or the `{ value = 0.5, unit = "usd" }` table.
        struct AmountVisitor;

        impl<'de> serde::de::Visitor<'de> for AmountVisitor {
            type Value = Amount;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"<value> <unit>\" or a table { value, unit }")
            }

            fn visit_str<E>(self, text: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let Some((value, unit)) = text.trim().split_once(' ') else {
                    return Err(E::invalid_value(
                        serde::de::Unexpected::Str(text),
                        &"\"<value> <unit>\" or a table { value, unit }",
                    ));
                };
                Amount::checked(value.trim().parse().map_err(E::custom)?, unit).map_err(E::custom)
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut value: Option<f64> = None;
                let mut unit: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "value" => value = Some(map.next_value()?),
                        "unit" => unit = Some(map.next_value()?),
                        other => {
                            return Err(serde::de::Error::unknown_field(other, &["value", "unit"]));
                        }
                    }
                }
                let value = value.ok_or_else(|| serde::de::Error::missing_field("value"))?;
                let unit = unit.ok_or_else(|| serde::de::Error::missing_field("unit"))?;
                Amount::checked(value, &unit).map_err(serde::de::Error::custom)
            }
        }

        deserializer.deserialize_any(AmountVisitor)
    }
}

/// One `[[arbiter.schedule]]` window: which days, which hours, which
/// providers in which order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScheduleEntry {
    /// Short name for logs, e.g. `"weekday-evening"`.
    pub name: String,
    /// Days the window is active. Empty = every day.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<Weekday>,
    /// Start of the window, `HH:MM` in `arbiter.timezone`. A `from` later
    /// than `to` wraps midnight: 17:00 → 07:00 covers the night.
    pub from: String,
    /// End of the window, `HH:MM`, or `24:00` for midnight.
    pub to: String,
    /// Providers to try in order; ids from `[arbiter.providers]`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    /// Per-provider window overrides for this time window, e.g.
    /// `thresholds.zaleris.windows.daily.max_pct = 80`. Only the fields
    /// present replace the provider's values.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub thresholds: BTreeMap<String, ScheduleThreshold>,
}

/// `[arbiter.schedule.thresholds.<id>]` — window overrides for one
/// provider inside a schedule entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScheduleThreshold {
    /// Overrides keyed by window name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub windows: BTreeMap<String, WindowLimit>,
}

/// A day of the week, written `"mon"`, `"tue"`, …
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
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
            if let Some(windows) = &p.show_windows
                && windows.iter().any(|w| w.trim().is_empty())
            {
                return Err(config_error(
                    path,
                    &format!("quota.providers.{id}: show_windows must not contain an empty name"),
                ));
            }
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
        self.validate_arbiter(path)?;
        Ok(())
    }

    /// `[arbiter]` checks. They run even while the arbiter is disabled, so
    /// a typo does not wait to bite until the arbiter is switched on; only
    /// the enablement requirements (providers, schedule, route targets)
    /// are tied to `enabled`.
    fn validate_arbiter(&self, path: &Path) -> Result<()> {
        let a = &self.arbiter;
        if let Some(name) = &a.timezone
            && jiff::tz::TimeZone::get(name).is_err()
        {
            return Err(config_error(
                path,
                &format!("arbiter.timezone {name:?} is not a known IANA time zone"),
            ));
        }
        if a.manual_cooldown_secs == 0 {
            return Err(config_error(
                path,
                "arbiter.manual_cooldown_secs must be at least 1",
            ));
        }
        if a.min_stay_secs == 0 {
            return Err(config_error(
                path,
                "arbiter.min_stay_secs must be at least 1",
            ));
        }
        if !(0.0..=100.0).contains(&a.resume_pct) {
            return Err(config_error(
                path,
                "arbiter.resume_pct must be between 0 and 100",
            ));
        }
        if !(0.0..=100.0).contains(&a.default_max_pct) {
            return Err(config_error(
                path,
                "arbiter.default_max_pct must be between 0 and 100",
            ));
        }
        if !a.min_eta_minutes.is_finite() || a.min_eta_minutes < 0.0 {
            return Err(config_error(
                path,
                "arbiter.min_eta_minutes must be 0 or a positive number of minutes",
            ));
        }
        if a.probe_interval_secs != 0 && a.probe_interval_secs < 5 {
            return Err(config_error(
                path,
                "arbiter.probe_interval_secs must be 0 (off) or at least 5",
            ));
        }
        for agent in &a.agents {
            if agent.trim().is_empty() {
                return Err(config_error(
                    path,
                    "arbiter.agents must not contain an empty agent id",
                ));
            }
        }
        for (id, p) in &a.providers {
            let section = format!("arbiter.providers.{id}");
            if id.trim().is_empty() {
                return Err(config_error(
                    path,
                    "arbiter.providers: provider id must not be empty",
                ));
            }
            if p.switch_provider
                .as_deref()
                .is_some_and(|s| s.trim().is_empty())
            {
                return Err(config_error(
                    path,
                    &format!("{section}: switch_provider must not be empty"),
                ));
            }
            for model in &p.models {
                if model.id.trim().is_empty() {
                    return Err(config_error(
                        path,
                        &format!("{section}: model id must not be empty"),
                    ));
                }
            }
            for (window, limit) in &p.windows {
                if window.trim().is_empty() {
                    return Err(config_error(
                        path,
                        &format!("{section}: window name must not be empty"),
                    ));
                }
                check_window_limit(path, &format!("{section}.windows.{window}"), limit)?;
            }
            if let Some(burn) = &p.burn {
                let b = format!("{section}.burn");
                if burn.window.trim().is_empty() {
                    return Err(config_error(
                        path,
                        &format!("{b}: window must not be empty"),
                    ));
                }
                // `" 5h "` would never match a reading's window name.
                if burn.window.trim() != burn.window {
                    return Err(config_error(
                        path,
                        &format!("{b}: window must not have surrounding whitespace"),
                    ));
                }
                if !burn.hours.is_finite() || burn.hours <= 0.0 {
                    return Err(config_error(
                        path,
                        &format!("{b}: hours must be a positive number"),
                    ));
                }
                if !(burn.used_max_pct > 0.0 && burn.used_max_pct <= 100.0) {
                    return Err(config_error(
                        path,
                        &format!("{b}: used_max_pct must be above 0 and at most 100"),
                    ));
                }
            }
            if let Some(probe) = &p.probe {
                let s = format!("{section}.probe");
                if let Some(model) = &probe.model
                    && model.trim().is_empty()
                {
                    return Err(config_error(path, &format!("{s}: model must not be empty")));
                }
                if let Some(url) = &probe.url
                    && url.trim().is_empty()
                {
                    return Err(config_error(path, &format!("{s}: url must not be empty")));
                }
            }
        }
        for (i, entry) in a.schedule.iter().enumerate() {
            let section = format!("arbiter.schedule[{i}]");
            if entry.name.trim().is_empty() {
                return Err(config_error(
                    path,
                    &format!("{section}: name must not be empty"),
                ));
            }
            for (id, over) in &entry.thresholds {
                if !a.providers.contains_key(id) {
                    return Err(config_error(
                        path,
                        &format!(
                            "{section}: thresholds.{id} is not a provider in arbiter.providers"
                        ),
                    ));
                }
                for (window, limit) in &over.windows {
                    if window.trim().is_empty() {
                        return Err(config_error(
                            path,
                            &format!("{section}: window name must not be empty"),
                        ));
                    }
                    check_window_limit(
                        path,
                        &format!("{section}.thresholds.{id}.windows.{window}"),
                        limit,
                    )?;
                }
            }
            let from = parse_hhmm(&entry.from, false).ok_or_else(|| {
                config_error(
                    path,
                    &format!(
                        "{section}: from must be HH:MM before 24:00, got {:?}",
                        entry.from
                    ),
                )
            })?;
            let to = parse_hhmm(&entry.to, true).ok_or_else(|| {
                config_error(
                    path,
                    &format!("{section}: to must be HH:MM or 24:00, got {:?}", entry.to),
                )
            })?;
            if from == to {
                return Err(config_error(
                    path,
                    &format!("{section}: from and to must not be equal"),
                ));
            }
            for id in &entry.order {
                if id.trim().is_empty() {
                    return Err(config_error(
                        path,
                        &format!("{section}: order entries must not be empty"),
                    ));
                }
                if !a.providers.contains_key(id) {
                    return Err(config_error(
                        path,
                        &format!(
                            "{section}: order entry {id:?} is not a provider in arbiter.providers"
                        ),
                    ));
                }
            }
        }
        if a.enabled {
            if a.providers.is_empty() {
                return Err(config_error(
                    path,
                    "arbiter.enabled needs at least one [arbiter.providers.<id>] entry",
                ));
            }
            if a.schedule.is_empty() {
                return Err(config_error(
                    path,
                    "arbiter.enabled needs at least one [[arbiter.schedule]] entry",
                ));
            }
            // Route targets must stay inside the allowlist: the arbiter is
            // the single source of truth, so a route cannot send sessions
            // to a provider or model it does not manage.
            for (i, rule) in self.quota.routes.iter().enumerate() {
                let Some((provider, model)) = rule.target() else {
                    continue;
                };
                let allowed = a.providers.iter().any(|(key, p)| {
                    p.switch_provider.as_deref().unwrap_or(key.as_str()) == provider
                        && p.models
                            .iter()
                            .any(|m| m.id == model && m.tier == ModelTier::Default)
                });
                if !allowed {
                    return Err(config_error(
                        path,
                        &format!(
                            "quota.routes[{i}]: target {} is not in the arbiter allowlist: the \
                             provider must be an [arbiter.providers] key or its switch_provider \
                             and the model must be listed there with tier = \"default\"",
                            rule.model
                        ),
                    ));
                }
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

/// One `[…windows.<name>]` limit: `max_pct` in 0..=100, `min_remaining` a
/// finite, non-negative amount with a unit.
fn check_window_limit(path: &Path, section: &str, limit: &WindowLimit) -> Result<()> {
    if let Some(pct) = limit.max_pct
        && !(0.0..=100.0).contains(&pct)
    {
        return Err(config_error(
            path,
            &format!("{section}: max_pct must be between 0 and 100"),
        ));
    }
    if let Some(amount) = &limit.min_remaining
        && let Err(problem) = Amount::checked(amount.value, &amount.unit)
    {
        return Err(config_error(
            path,
            &format!("{section}: min_remaining {problem}"),
        ));
    }
    Ok(())
}

/// `"HH:MM"` as (hour, minute). `"24:00"` is valid only as a window end
/// (`allow_24`).
fn parse_hhmm(text: &str, allow_24: bool) -> Option<(u8, u8)> {
    let (h, m) = text.trim().split_once(':')?;
    let h: u8 = h.parse().ok()?;
    let m: u8 = m.parse().ok()?;
    if m > 59 || h > 23 + u8::from(allow_24) || (h == 24 && m != 0) {
        return None;
    }
    Some((h, m))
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
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    write_text(path, &text)
}

/// Write `text` to `path` through a temporary file and a rename, so a
/// crash mid-write cannot leave half a document. A file that already exists
/// keeps its permissions.
/// The mode a config file gets when it is created — private either way.
#[cfg(unix)]
fn private_mode() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o600)
}

// Windows has no mode bits — an ACL decides who reads a new file. Going
// through `from_mode` keeps the owner-write bit set, so the file stays
// writable and (unlike a readonly mark) replaceable later.
#[cfg(windows)]
fn private_mode() -> std::fs::Permissions {
    use std::os::windows::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o600)
}

fn write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let previous = std::fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::set_permissions(&tmp, previous.unwrap_or_else(private_mode))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Replace the file with the document in `draft`, once that document
/// parses as a whole — the rule of `set_value`, for an editor that rewrote
/// everything. `base` is the untouched copy the draft was taken from: when
/// the live file no longer matches it, the file was changed on the way and
/// nothing is written. The previous file is kept beside it as
/// `<file>.bak`. With `dry_run` the draft is only checked. Returns the
/// backup's path when one was written.
pub fn apply_document(
    path: &Path,
    draft: &Path,
    base: Option<&Path>,
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    let mut text = match std::fs::read_to_string(draft) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::InvalidInput {
                msg: format!("the draft {} does not exist", draft.display()),
            });
        }
        Err(e) => return Err(Error::Io(e)),
    };
    Config::parse(&text, draft)?;
    if let Some(base) = base {
        if base == path {
            return Err(Error::InvalidInput {
                msg: format!(
                    "{} must not be given as its own base — the origin check would compare the file with itself",
                    base.display()
                ),
            });
        }
        if read_or_empty(path)? != read_or_empty(base)? {
            return Err(Error::InvalidInput {
                msg: format!(
                    "{} changed since the draft was taken from {} — take a fresh draft and make the change again",
                    path.display(),
                    base.display()
                ),
            });
        }
    }
    if dry_run {
        return Ok(None);
    }
    let backup = if path.exists() {
        let backup = PathBuf::from(format!("{}.bak", path.display()));
        std::fs::copy(path, &backup)?;
        Some(backup)
    } else {
        None
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    write_text(path, &text)?;
    Ok(backup)
}

/// A file's text; a missing file reads as empty.
fn read_or_empty(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(Error::Io(e)),
    }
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

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn apply_replaces_the_file_once_the_draft_parses_and_keeps_a_backup() {
        let dir = tmp("apply");
        let (live, base, draft) = (
            dir.join("config.toml"),
            dir.join("base.toml"),
            dir.join("draft.toml"),
        );
        let old = "[quota]\nwarn_pct = 90 # hand-written\n";
        write(&base, old);
        write(&live, old);
        write(&draft, "[quota]\nwarn_pct = 91\n");
        let backup = apply_document(&live, &draft, Some(&base), false).unwrap();
        assert_eq!(backup, Some(dir.join("config.toml.bak")));
        assert_eq!(read(&live), "[quota]\nwarn_pct = 91\n");
        assert_eq!(read(&dir.join("config.toml.bak")), old);
        assert!(!dir.join("config.toml.tmp").exists());
    }

    #[test]
    fn apply_refuses_a_draft_that_does_not_parse_and_leaves_the_file_alone() {
        let dir = tmp("apply-invalid");
        let (live, base, draft) = (
            dir.join("config.toml"),
            dir.join("base.toml"),
            dir.join("draft.toml"),
        );
        let old = "[quota]\nwarn_pct = 90\n";
        write(&base, old);
        write(&live, old);
        write(&draft, "[quota]\nwarn_pct = 99\nstop_pct = 90\n");
        for dry_run in [false, true] {
            let err = apply_document(&live, &draft, Some(&base), dry_run).unwrap_err();
            assert!(
                err.to_string()
                    .contains("stop_pct must be greater than warn_pct"),
                "{err}"
            );
        }
        assert_eq!(read(&live), old);
        assert!(!dir.join("config.toml.bak").exists());
    }

    #[test]
    fn apply_refuses_when_the_file_changed_under_the_draft() {
        let dir = tmp("apply-stale");
        let (live, base, draft) = (
            dir.join("config.toml"),
            dir.join("base.toml"),
            dir.join("draft.toml"),
        );
        let old = "[quota]\nwarn_pct = 90\n";
        let moved_on = "[quota]\nwarn_pct = 90\ninterval_secs = 120\n";
        write(&base, old);
        write(&live, moved_on);
        write(&draft, "[quota]\nwarn_pct = 91\n");
        let err = apply_document(&live, &draft, Some(&base), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("changed since the draft was taken"),
            "{err}"
        );
        assert_eq!(read(&live), moved_on);
        assert!(!dir.join("config.toml.bak").exists());
    }

    #[test]
    fn apply_without_a_base_writes_anyway_and_a_dry_run_writes_nothing() {
        let dir = tmp("apply-dry");
        let (live, base, draft) = (
            dir.join("config.toml"),
            dir.join("base.toml"),
            dir.join("draft.toml"),
        );
        let new = "[quota]\nwarn_pct = 91";
        write(&base, "[arbiter]\nenabled = false\n");
        write(&live, "[arbiter]\nenabled = false\n");
        write(&draft, new);
        // A dry run parses, notices nothing else, and leaves everything.
        assert_eq!(
            apply_document(&live, &draft, Some(&base), true).unwrap(),
            None
        );
        assert_eq!(read(&live), "[arbiter]\nenabled = false\n");
        // No base given: the draft wins over whatever is there, and what was
        // there is kept as the backup.
        let backup = apply_document(&live, &draft, None, false).unwrap();
        assert_eq!(read(&live), "[quota]\nwarn_pct = 91\n");
        assert_eq!(read(&backup.unwrap()), "[arbiter]\nenabled = false\n");
    }

    #[cfg(unix)]
    #[test]
    fn apply_creates_a_missing_file_and_a_replacement_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("apply-new");
        let (live, draft) = (dir.join("config.toml"), dir.join("draft.toml"));
        write(&draft, "[quota]\nwarn_pct = 90\n");
        // Nothing to back up yet, and a new file is private right away — it
        // does not inherit the umask.
        assert_eq!(apply_document(&live, &draft, None, false).unwrap(), None);
        assert_eq!(read(&live), "[quota]\nwarn_pct = 90\n");
        assert!(!dir.join("config.toml.bak").exists());
        let mode = std::fs::metadata(&live).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        write(&draft, "[quota]\nwarn_pct = 91\n");
        assert!(
            apply_document(&live, &draft, None, false)
                .unwrap()
                .is_some()
        );
        let mode = std::fs::metadata(&live).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn apply_rejects_a_base_that_is_the_file_itself() {
        let dir = tmp("apply-self-base");
        let (live, draft) = (dir.join("config.toml"), dir.join("draft.toml"));
        write(&live, "[quota]\nwarn_pct = 90\n");
        write(&draft, "[quota]\nwarn_pct = 91\n");
        let err = apply_document(&live, &draft, Some(&live), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("must not be given as its own base"),
            "unexpected: {err}"
        );
        assert_eq!(read(&live), "[quota]\nwarn_pct = 90\n");
    }

    #[test]
    fn apply_needs_a_draft_to_read() {
        let dir = tmp("apply-missing");
        let err = apply_document(
            &dir.join("config.toml"),
            &dir.join("nowhere.toml"),
            None,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert!(!dir.join("config.toml").exists());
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

    #[test]
    fn arbiter_defaults_to_disabled_and_empty() {
        let cfg = Config::parse("[quota]\n", Path::new("config.toml")).unwrap();
        assert!(!cfg.arbiter.enabled);
        assert!(cfg.arbiter.timezone.is_none());
        assert_eq!(cfg.arbiter.manual_cooldown_secs, 1800);
        assert_eq!(cfg.arbiter.min_stay_secs, 600);
        assert_eq!(cfg.arbiter.resume_pct, 80.0);
        assert!(cfg.arbiter.providers.is_empty());
        assert!(cfg.arbiter.schedule.is_empty());
    }

    #[test]
    fn arbiter_full_example_parses() {
        let text = r#"
[arbiter]
enabled = true
timezone = "Asia/Jakarta"
manual_cooldown_secs = 1800
min_stay_secs = 600
resume_pct = 80

[arbiter.providers.zai-coding-plan]
switch_provider = "zai-coding-sleev"
models = [
  { id = "glm-5.3-flash", tier = "default" },
  { id = "glm-5.4", tier = "flagship" },
]
[arbiter.providers.zai-coding-plan.windows.5h]
max_pct = 95
[arbiter.providers.zai-coding-plan.windows.7d]
max_pct = 95

[arbiter.providers.zaleris]
models = [ { id = "deepseek-v4.1-flash-1214" } ]
[arbiter.providers.zaleris.windows.daily]
max_pct = 95
min_remaining = "0.50 usd"

[arbiter.providers.openkodo]
models = [ { id = "deepseek-v4.1-flash-1214" } ]

[arbiter.providers.routerplus]
models = [ { id = "deepseek/deepseek-v4.1-flash-1214" } ]

[[arbiter.schedule]]
name = "weekday-evening"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "17:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
[arbiter.schedule.thresholds.zaleris.windows.daily]
max_pct = 80
"#;
        let cfg = Config::parse(text, Path::new("config.toml")).unwrap();
        let a = &cfg.arbiter;
        assert!(a.enabled);
        assert_eq!(a.timezone.as_deref(), Some("Asia/Jakarta"));
        assert_eq!(a.manual_cooldown_secs, 1800);
        assert_eq!(a.min_stay_secs, 600);
        assert_eq!(a.resume_pct, 80.0);

        let zai = &a.providers["zai-coding-plan"];
        assert_eq!(zai.enabled, None);
        assert_eq!(zai.switch_provider.as_deref(), Some("zai-coding-sleev"));
        assert_eq!(
            zai.models[0],
            ModelRule {
                id: "glm-5.3-flash".into(),
                tier: ModelTier::Default,
            }
        );
        assert_eq!(
            zai.models[1],
            ModelRule {
                id: "glm-5.4".into(),
                tier: ModelTier::Flagship,
            }
        );
        assert_eq!(zai.windows["5h"].max_pct, Some(95.0));
        assert_eq!(zai.windows["7d"].max_pct, Some(95.0));

        let zaleris = &a.providers["zaleris"];
        assert_eq!(zaleris.switch_provider, None);
        assert_eq!(zaleris.models[0].tier, ModelTier::Default); // tier defaults
        let daily = &zaleris.windows["daily"];
        assert_eq!(daily.max_pct, Some(95.0));
        let amount = daily.min_remaining.as_ref().unwrap();
        assert_eq!(
            amount,
            &Amount {
                value: 0.5,
                unit: "usd".into(),
            }
        );
        assert_eq!(amount.to_string(), "0.5 usd");

        assert_eq!(a.schedule.len(), 1);
        let entry = &a.schedule[0];
        assert_eq!(entry.name, "weekday-evening");
        assert_eq!(
            entry.days,
            [
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri
            ]
        );
        assert_eq!(entry.from, "17:00");
        assert_eq!(entry.to, "24:00");
        assert_eq!(
            entry.order,
            ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
        );
        // The override keeps only max_pct; nothing else is wiped.
        assert_eq!(
            entry.thresholds["zaleris"].windows["daily"],
            WindowLimit {
                max_pct: Some(80.0),
                min_remaining: None,
                measure: None,
            }
        );
    }

    #[test]
    fn a_burn_rule_is_read_as_written_and_is_absent_by_default() {
        let path = Path::new("config.toml");
        let cfg = Config::parse(
            "[arbiter.providers.zaleris]\nmodels = [{ id = \"m\" }]\n\n[arbiter.providers.zaleris.burn]\nwindow = \"daily\"\nhours = 12\nused_max_pct = 80\n",
            path,
        )
        .unwrap();
        assert_eq!(
            cfg.arbiter.providers["zaleris"].burn,
            Some(BurnRule {
                window: "daily".into(),
                hours: 12.0,
                used_max_pct: 80.0,
            })
        );
        // The whole window may be burned down; none of it is not a rule.
        let all = Config::parse(
            "[arbiter.providers.zaleris.burn]\nwindow = \"daily\"\nhours = 12\nused_max_pct = 100\n",
            path,
        )
        .unwrap();
        assert_eq!(
            all.arbiter.providers["zaleris"]
                .burn
                .as_ref()
                .map(|b| b.used_max_pct),
            Some(100.0)
        );
        let plain = Config::parse("[arbiter]\n", path).unwrap();
        assert!(plain.arbiter.providers.is_empty());
    }

    #[test]
    fn arbiter_values_are_checked_even_when_disabled() {
        let path = Path::new("config.toml");
        let err = Config::parse("[arbiter]\ntimezone = \"Not/AZone\"\n", path).unwrap_err();
        assert!(
            err.to_string().contains("is not a known IANA time zone"),
            "{err}"
        );
        for (text, want) in [
            (
                "[arbiter]\nmanual_cooldown_secs = 0\n",
                "manual_cooldown_secs must be at least 1",
            ),
            (
                "[arbiter]\nmin_stay_secs = 0\n",
                "min_stay_secs must be at least 1",
            ),
            (
                "[arbiter]\nresume_pct = 101\n",
                "resume_pct must be between 0 and 100",
            ),
            (
                "[arbiter.providers.p.windows.5h]\nmax_pct = 101\n",
                "arbiter.providers.p.windows.5h: max_pct must be between 0 and 100",
            ),
            (
                "[arbiter.providers.p]\nmodels = [{ id = \"\" }]\n",
                "model id must not be empty",
            ),
            (
                "[arbiter.providers.\"\".windows.5h]\nmax_pct = 5\n",
                "provider id must not be empty",
            ),
            (
                "[[arbiter.schedule]]\nname = \"n\"\nfrom = \"17:00\"\nto = \"16:60\"\n",
                "to must be HH:MM or 24:00, got \"16:60\"",
            ),
            (
                "[[arbiter.schedule]]\nname = \"n\"\nfrom = \"17:00\"\nto = \"07:00\"\norder = [\"\"]\n",
                "order entries must not be empty",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \"5h\"\nhours = 0\nused_max_pct = 90\n",
                "arbiter.providers.p.burn: hours must be a positive number",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \"5h\"\nhours = -1\nused_max_pct = 90\n",
                "burn: hours must be a positive number",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \" \"\nhours = 1\nused_max_pct = 90\n",
                "burn: window must not be empty",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \" 5h \"\nhours = 1\nused_max_pct = 90\n",
                "burn: window must not have surrounding whitespace",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \"5h\"\nhours = 1\nused_max_pct = 0\n",
                "burn: used_max_pct must be above 0 and at most 100",
            ),
            (
                "[arbiter.providers.p.burn]\nwindow = \"5h\"\nhours = 1\nused_max_pct = 101\n",
                "used_max_pct must be above 0 and at most 100",
            ),
            (
                "[arbiter]\nprobe_interval_secs = 3\n",
                "arbiter.probe_interval_secs must be 0 (off) or at least 5",
            ),
            (
                "[arbiter.providers.p.probe]\nmodel = \"\"\n",
                "arbiter.providers.p.probe: model must not be empty",
            ),
            (
                "[arbiter.providers.p.probe]\nurl = \" \"\n",
                "arbiter.providers.p.probe: url must not be empty",
            ),
            (
                "[quota.providers.p]\nshow_windows = [\"5h\", \"\"]\n",
                "quota.providers.p: show_windows must not contain an empty name",
            ),
        ] {
            let err = Config::parse(text, path).unwrap_err();
            assert!(err.to_string().contains(want), "{err}");
        }
    }

    #[test]
    fn probe_rules_and_show_windows_are_read_as_written() {
        let path = Path::new("config.toml");
        let cfg = Config::parse(
            r#"
[arbiter]
probe_interval_secs = 300

[arbiter.providers.zaleris]
models = [{ id = "deepseek-v4.1-flash-1214" }]

[arbiter.providers.zaleris.probe]
kind = "models"
model = "deepseek-v4.1-flash-1214"
url = "https://ai.zaleris.com/v1"

[quota.providers.openkodo]
show_windows = ["5h", "7d"]
"#,
            path,
        )
        .unwrap();
        let probe = cfg.arbiter.providers["zaleris"].probe.as_ref().unwrap();
        assert_eq!(probe.kind, ProbeKind::Models);
        assert_eq!(probe.model.as_deref(), Some("deepseek-v4.1-flash-1214"));
        assert_eq!(probe.url.as_deref(), Some("https://ai.zaleris.com/v1"));
        assert_eq!(
            cfg.quota.providers["openkodo"].show_windows.as_deref(),
            Some(&["5h".to_owned(), "7d".to_owned()][..])
        );

        // Defaults: probing off, every rule inherited.
        let plain = Config::parse("[arbiter]\n", path).unwrap();
        assert_eq!(plain.arbiter.probe_interval_secs, 0);
        assert!(plain.arbiter.providers.values().all(|p| p.probe.is_none()));
    }

    #[test]
    fn arbiter_schedule_is_validated_and_windows_wrap_midnight() {
        let path = Path::new("config.toml");
        let entry = |from: &str, to: &str, order: &str| {
            format!(
                "[arbiter]\nenabled = true\n\n[arbiter.providers.zaleris]\nmodels = [ {{ id = \"m\" }} ]\n\n[[arbiter.schedule]]\nname = \"n\"\nfrom = \"{from}\"\nto = \"{to}\"\norder = {order}\n"
            )
        };
        let err = Config::parse(&entry("17:00", "24:00", "[\"ghost\"]"), path).unwrap_err();
        assert!(
            err.to_string()
                .contains("order entry \"ghost\" is not a provider in arbiter.providers"),
            "{err}"
        );

        // Overnight: from > to wraps midnight and is fine.
        Config::parse(&entry("17:00", "07:00", "[\"zaleris\"]"), path).unwrap();
        Config::parse(&entry("00:00", "24:00", "[\"zaleris\"]"), path).unwrap();

        // Same-day from == to is an error; from may not be 24:00.
        let err = Config::parse(&entry("17:00", "17:00", "[\"zaleris\"]"), path).unwrap_err();
        assert!(
            err.to_string().contains("from and to must not be equal"),
            "{err}"
        );
        let err = Config::parse(&entry("24:00", "07:00", "[\"zaleris\"]"), path).unwrap_err();
        assert!(
            err.to_string()
                .contains("from must be HH:MM before 24:00, got \"24:00\""),
            "{err}"
        );
    }

    #[test]
    fn route_targets_respect_the_arbiter_allowlist_only_when_enabled() {
        let path = Path::new("config.toml");
        let route = "[[quota.routes]]\nfrom = \"zai\"\nmodel = \"zaleris/glm-9-ultra\"\n";
        let schedule = "[[arbiter.schedule]]\nname = \"n\"\nfrom = \"00:00\"\nto = \"24:00\"\n";
        let zaleris =
            "[arbiter.providers.zaleris]\nmodels = [ { id = \"deepseek-v4.1-flash-1214\" } ]\n";

        // Disabled: any target still parses.
        Config::parse(&format!("[arbiter]\n{zaleris}{route}"), path).unwrap();

        // Enabled: the model is not in the allowlist.
        let err = Config::parse(
            &format!("[arbiter]\nenabled = true\n{zaleris}{schedule}{route}"),
            path,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("is not in the arbiter allowlist"),
            "{err}"
        );

        // Enabled, but flagship: manual-only, still rejected.
        let flagship = "[arbiter.providers.zaleris]\nmodels = [ { id = \"glm-9-ultra\", tier = \"flagship\" } ]\n";
        let err = Config::parse(
            &format!("[arbiter]\nenabled = true\n{flagship}{schedule}{route}"),
            path,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("is not in the arbiter allowlist"),
            "{err}"
        );

        // Enabled and allowlisted as default: accepted.
        let default = "[arbiter.providers.zaleris]\nmodels = [ { id = \"glm-9-ultra\" } ]\n";
        Config::parse(
            &format!("[arbiter]\nenabled = true\n{default}{schedule}{route}"),
            path,
        )
        .unwrap();

        // A target may also be matched through switch_provider.
        let route2 =
            "[[quota.routes]]\nfrom = \"zai\"\nmodel = \"zai-coding-sleev/glm-5.3-flash\"\n";
        let switched = "[arbiter.providers.zai-coding-plan]\nswitch_provider = \"zai-coding-sleev\"\nmodels = [ { id = \"glm-5.3-flash\" } ]\n";
        Config::parse(
            &format!("[arbiter]\nenabled = true\n{switched}{schedule}{route2}"),
            path,
        )
        .unwrap();
    }

    #[test]
    fn amounts_and_window_limits_parse_and_reject_bad_values() {
        let path = Path::new("config.toml");
        let limit = |body: &str| {
            Config::parse(
                &format!("[arbiter.providers.zaleris.windows.daily]\n{body}"),
                path,
            )
            .unwrap()
            .arbiter
            .providers["zaleris"]
                .windows["daily"]
                .clone()
        };

        // String form, table form, Display, unit normalisation.
        let amount = limit("min_remaining = \"0.50 usd\"").min_remaining.unwrap();
        assert_eq!(
            amount,
            Amount {
                value: 0.5,
                unit: "usd".into(),
            }
        );
        assert_eq!(amount.to_string(), "0.5 usd");
        let amount = limit("min_remaining = { value = 500, unit = \"Coins\" }")
            .min_remaining
            .unwrap();
        assert_eq!(
            amount,
            Amount {
                value: 500.0,
                unit: "coins".into(),
            }
        );

        // measure parses lowercase and defaults to None (auto).
        assert_eq!(limit("max_pct = 80").measure, None);
        assert_eq!(
            limit("max_pct = 80\nmeasure = \"pct\"").measure,
            Some(Measure::Pct)
        );

        for bad in [
            "\"0.50\"",    // no unit
            "\"\"",        // empty
            "\"-1 usd\"",  // negative
            "\"nan usd\"", // non-finite
            "{ value = -0.5, unit = \"usd\" }",
            "{ value = 1, unit = \"\" }",
            "{ value = 1, unit = \"usd\", extra = 2 }",
        ] {
            let text = format!("min_remaining = {bad}");
            assert!(Config::parse(&text, path).is_err(), "{bad}");
        }
        let err = Config::parse(
            "[arbiter.providers.p.windows.daily]\nmin_remaining = \"-1 usd\"\n",
            path,
        )
        .unwrap_err();
        assert!(err.to_string().contains("must not be negative"), "{err}");
    }
}
