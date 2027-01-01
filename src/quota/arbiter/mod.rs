// ===========================================================================
// quota/arbiter — pick the best allowlisted model for right now.
//
// The arbiter is pure policy: the time, the stored quota readings and the
// `[arbiter]` config go in, one `Decision` comes out. It never talks to
// OpenCode — that is `enforce.rs`, the only place that switches a session
// or patches config. Keeping the two apart is what makes `arbiter pick
// --json` the very answer the daemon acts on, and the hand-off contract for
// other clients (Pi).
//
//   schedule entry in force ──▶ the order to try
//   per candidate: health  (ok | spent | unknown | off)
//                  target? (healthy, in the order, not held out, not about
//                           to run dry)
//   ──▶ the first eligible candidate in order is the pick
//
// Health decides what happens to sessions already on the provider:
//
//   ok       fresh reading, every limit passed    stay; a valid target
//   spent    a limit is crossed, the provider says it is exhausted, or it
//            is held out after crossing one       move off now
//   unknown  the reading is stale or failed       not a target — but stay,
//                                                 nothing says it got worse
//   off      disabled, or no credential           never a target
// ===========================================================================

pub mod enforce;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{
    Amount, ArbiterConfig, ArbiterProvider, Measure, ModelRule, ModelTier, ScheduleEntry, Weekday,
};
use crate::error::{Error, Result};

use super::format::fmt_pct;
use super::snapshot::{Level, QuotaSnapshot, WindowStat};

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

/// What the readings say about a provider — and, with it, what happens to
/// the sessions already running there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    /// Fresh reading, every limit passed: stay, and a valid target.
    Ok,
    /// A limit is crossed, the provider says it is exhausted, or it is held
    /// out after crossing one: sessions move off now.
    Spent,
    /// The reading is stale or failed: not a target, but sessions already
    /// there stay.
    Unknown,
    /// Disabled in config, or no credential for it: skipped, never a target.
    Off,
}

/// One window of one candidate, against the limits in force.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowView {
    pub name: String,
    pub used_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pct: Option<f64>,
    /// `<value> <unit>`, as configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_remaining: Option<String>,
    /// False when the window crossed a limit.
    pub ok: bool,
    /// Limits that could not be checked, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One provider's verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    /// The quota provider id: the `[arbiter.providers.<id>]` key.
    pub provider: String,
    /// The OpenCode provider id a switch targets.
    pub switch_provider: String,
    /// The `default`-tier model a switch targets; absent when the
    /// allowlist is flagship-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub health: Health,
    /// Healthy, but the primary window is about to run dry: fine to stay,
    /// not worth moving to.
    #[serde(default)]
    pub short: bool,
    /// Held out since crossing a limit, until its windows recover.
    #[serde(default)]
    pub held: bool,
    /// The pick.
    pub eligible: bool,
    /// Position in the order in force; absent when the entry leaves the
    /// provider out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    /// Why it is not eligible; empty when it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowView>,
}

/// The model to run on, as OpenCode spells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub provider: String,
    pub switch_provider: String,
    pub model: String,
}

impl Pick {
    /// `provider/model`, the form `POST /api/session/{id}/model` takes.
    pub fn model_ref(&self) -> String {
        format!("{}/{}", self.switch_provider, self.model)
    }
}

impl From<&Candidate> for Pick {
    fn from(c: &Candidate) -> Pick {
        Pick {
            provider: c.provider.clone(),
            switch_provider: c.switch_provider.clone(),
            model: c.model.clone().unwrap_or_default(),
        }
    }
}

/// Everything `arbiter pick` has to say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub at_ms: i64,
    /// The local wall-clock time, RFC 9557.
    pub local_time: String,
    pub timezone: String,
    /// The schedule entry in force; absent when none covers the time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// That entry's days and hours, e.g. `mon–fri 23:00–24:00`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// The order tried, provider ids.
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<Pick>,
    pub candidates: Vec<Candidate>,
}

impl Decision {
    pub fn candidate(&self, provider: &str) -> Option<&Candidate> {
        self.candidates.iter().find(|c| c.provider == provider)
    }
}

/// A provider crossed a limit and was moved off. It stays out until every
/// recorded window either reads under `resume_pct` or starts a new cycle —
/// the hysteresis that keeps a sliding window from flapping around the
/// threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub since_ms: i64,
    pub windows: Vec<HeldWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldWindow {
    pub name: String,
    pub resets_at_ms: Option<i64>,
}

/// Whether `held` still applies. A window that the provider no longer
/// reports counts as recovered: there is nothing left to hold against.
pub fn held_out(held: &Held, snap: Option<&QuotaSnapshot>, resume_pct: f64) -> bool {
    let Some(snap) = snap else {
        return !held.windows.is_empty();
    };
    held.windows.iter().any(|h| {
        snap.windows
            .iter()
            .find(|w| w.name == h.name)
            .is_some_and(|w| w.used_pct >= resume_pct && w.resets_at_ms == h.resets_at_ms)
    })
}

/// A provider whose *calls* are failing — an upstream limit, the API down —
/// while its own usage numbers may still read fine. Usage cannot see this;
/// a human (`arbiter fail`) or the OpenCode plugin (failure inbox) reports
/// it, and the arbiter keeps the provider out until `until_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Down {
    pub at_ms: i64,
    pub until_ms: i64,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

/// The moment a decision is made at, broken down the way the schedule
/// reads it.
#[derive(Debug, Clone)]
pub struct Clock {
    pub at_ms: i64,
    /// The real time readings are judged against for freshness and the ETA.
    /// The same as `at_ms`, except in a `--at` dry run, where the schedule
    /// is read at `at_ms` but the readings are the current ones.
    pub reading_now_ms: i64,
    /// Minutes past local midnight, 0..1440.
    pub minute: u32,
    pub weekday: Weekday,
    /// The local wall-clock time, e.g. `2027-01-01T13:05:00+07:00[Asia/Jakarta]`.
    pub iso: String,
    /// The IANA zone in force; `local` for the system zone when `timezone`
    /// is unset.
    pub timezone: String,
    pub zone: jiff::tz::TimeZone,
}

impl Clock {
    /// Now, in the configured zone.
    pub fn now(cfg: &ArbiterConfig) -> Result<Clock> {
        Clock::at(cfg, crate::schedule::now_ms())
    }

    /// The clock at `at_ms`, in the configured zone (the system's when
    /// `timezone` is unset).
    pub fn at(cfg: &ArbiterConfig, at_ms: i64) -> Result<Clock> {
        let zone = zone(cfg)?;
        let ts = jiff::Timestamp::from_millisecond(at_ms).map_err(|e| Error::InvalidInput {
            msg: format!("timestamp {at_ms} is out of range: {e}"),
        })?;
        let zoned = ts.to_zoned_datetime(zone.clone());
        let minute = (i32::from(zoned.hour()) * 60 + i32::from(zoned.minute())).max(0) as u32;
        Ok(Clock {
            at_ms,
            reading_now_ms: at_ms,
            minute,
            weekday: weekday_of(zoned.weekday()),
            iso: zoned.to_string(),
            timezone: cfg
                .timezone
                .clone()
                .unwrap_or_else(|| zone.iana_name().unwrap_or("local").to_owned()),
            zone,
        })
    }

    /// A clock for tests and dry runs: the minute of the day and the
    /// weekday given directly, no zone behind it.
    pub fn manual(at_ms: i64, minute: u32, weekday: Weekday) -> Clock {
        Clock {
            at_ms,
            reading_now_ms: at_ms,
            minute,
            weekday,
            iso: String::new(),
            timezone: String::new(),
            zone: jiff::tz::TimeZone::UTC,
        }
    }

    /// The local date and time of another instant, in this clock's zone.
    pub fn stamp(&self, at_ms: i64) -> Option<String> {
        let ts = jiff::Timestamp::from_millisecond(at_ms).ok()?;
        let text = ts
            .to_zoned_datetime(self.zone.clone())
            .strftime("%Y-%m-%d %H:%M")
            .to_string();
        Some(text)
    }
}

fn zone(cfg: &ArbiterConfig) -> Result<jiff::tz::TimeZone> {
    match &cfg.timezone {
        Some(name) => jiff::tz::TimeZone::get(name).map_err(|e| Error::InvalidInput {
            msg: format!("arbiter.timezone {name:?}: {e}"),
        }),
        None => Ok(jiff::ZonedDateTime::now().time_zone().clone()),
    }
}

fn weekday_of(day: jiff::civil::Weekday) -> Weekday {
    match day.to_monday_zero_offset() {
        0 => Weekday::Mon,
        1 => Weekday::Tue,
        2 => Weekday::Wed,
        3 => Weekday::Thu,
        4 => Weekday::Fri,
        5 => Weekday::Sat,
        _ => Weekday::Sun,
    }
}

/// `mon–fri 23:00–24:00`: how a schedule entry is described.
pub fn describe_entry(entry: &ScheduleEntry) -> String {
    format!("{} {}–{}", describe_days(&entry.days), entry.from, entry.to)
}

/// `daily` when every day applies; runs of days are compressed to `mon–fri`.
fn describe_days(days: &[Weekday]) -> String {
    const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];
    if days.is_empty() || ALL.iter().all(|day| days.contains(day)) {
        return "daily".to_owned();
    }
    let mut runs: Vec<String> = Vec::new();
    let mut i = 0;
    while i < ALL.len() {
        if !days.contains(&ALL[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < ALL.len() && days.contains(&ALL[i]) {
            i += 1;
        }
        if i - start == 1 {
            runs.push(short_day(ALL[start]).to_owned());
        } else {
            runs.push(format!(
                "{}–{}",
                short_day(ALL[start]),
                short_day(ALL[i - 1])
            ));
        }
    }
    runs.join(", ")
}

fn short_day(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

fn previous(day: Weekday) -> Weekday {
    match day {
        Weekday::Mon => Weekday::Sun,
        Weekday::Tue => Weekday::Mon,
        Weekday::Wed => Weekday::Tue,
        Weekday::Thu => Weekday::Wed,
        Weekday::Fri => Weekday::Thu,
        Weekday::Sat => Weekday::Fri,
        Weekday::Sun => Weekday::Sat,
    }
}

/// `HH:MM` as minutes past midnight; `24:00` is 1440.
pub fn parse_hm(s: &str) -> Option<u32> {
    let (hours, minutes) = s.split_once(':')?;
    let hour: u32 = hours.trim().parse().ok()?;
    let minute: u32 = minutes.trim().parse().ok()?;
    (hour <= 24 && minute < 60)
        .then_some(hour * 60 + minute)
        .filter(|m| *m <= 1440)
}

// ---------------------------------------------------------------------------
// The schedule
// ---------------------------------------------------------------------------

/// The schedule entry in force at `clock`: the first match in file order.
pub fn schedule_at<'a>(cfg: &'a ArbiterConfig, clock: &Clock) -> Option<&'a ScheduleEntry> {
    cfg.schedule
        .iter()
        .find(|entry| entry_applies(entry, clock))
}

fn entry_applies(entry: &ScheduleEntry, clock: &Clock) -> bool {
    let (Some(from), Some(to)) = (parse_hm(&entry.from), parse_hm(&entry.to)) else {
        return false;
    };
    // `from > to` wraps midnight; `to = "24:00"` ends there.
    let in_window = if from < to {
        (from..to).contains(&clock.minute)
    } else {
        clock.minute >= from || clock.minute < to
    };
    if !in_window || entry.days.is_empty() {
        return in_window;
    }
    // An overnight entry belongs to the day it starts on: Saturday 03:00
    // is Friday's 17:00–07:00 window.
    let day = if to < from && clock.minute < to {
        previous(clock.weekday)
    } else {
        clock.weekday
    };
    entry.days.contains(&day)
}

/// The order to try: the entry's, or — when no entry covers the time —
/// every provider in order of first appearance across the schedule, then
/// config order.
pub fn order_at(cfg: &ArbiterConfig, entry: Option<&ScheduleEntry>) -> Vec<String> {
    if let Some(entry) = entry {
        return entry.order.clone();
    }
    let mut order: Vec<String> = Vec::new();
    for id in cfg
        .schedule
        .iter()
        .flat_map(|e| e.order.iter())
        .chain(cfg.providers.keys())
    {
        if !order.contains(id) {
            order.push(id.clone());
        }
    }
    order
}

/// The limits for one window: the provider's, with the schedule entry's
/// override on top — only the fields the override sets.
#[derive(Debug, Clone, Copy)]
pub struct Limits<'a> {
    pub max_pct: Option<f64>,
    pub min_remaining: Option<&'a Amount>,
    pub measure: Measure,
}

pub fn limits_for<'a>(
    cfg: &'a ArbiterConfig,
    entry: Option<&'a ScheduleEntry>,
    provider: &str,
    window: &str,
) -> Limits<'a> {
    let base = cfg
        .providers
        .get(provider)
        .and_then(|p| p.windows.get(window));
    let over = entry
        .and_then(|e| e.thresholds.get(provider))
        .and_then(|t| t.windows.get(window));
    let min_remaining = match over.and_then(|l| l.min_remaining.as_ref()) {
        Some(amount) => Some(amount),
        None => base.and_then(|l| l.min_remaining.as_ref()),
    };
    Limits {
        max_pct: over
            .and_then(|l| l.max_pct)
            .or_else(|| base.and_then(|l| l.max_pct))
            .or(Some(cfg.default_max_pct)),
        min_remaining,
        measure: over
            .and_then(|l| l.measure)
            .or_else(|| base.and_then(|l| l.measure))
            .unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// Judge every configured provider and pick the first eligible one in the
/// order in force.
pub fn evaluate(
    cfg: &ArbiterConfig,
    clock: &Clock,
    snapshots: &[QuotaSnapshot],
    held: &BTreeMap<String, Held>,
) -> Decision {
    evaluate_with(cfg, clock, snapshots, held, &BTreeMap::new())
}

/// `evaluate` plus the circuit breaker: a provider marked down is out
/// regardless of what its usage says, until its mark expires.
pub fn evaluate_with(
    cfg: &ArbiterConfig,
    clock: &Clock,
    snapshots: &[QuotaSnapshot],
    held: &BTreeMap<String, Held>,
    down: &BTreeMap<String, Down>,
) -> Decision {
    let entry = schedule_at(cfg, clock);
    let order = order_at(cfg, entry);
    let mut candidates: Vec<Candidate> = cfg
        .providers
        .iter()
        .map(|(id, prov)| {
            let snap = snapshots.iter().find(|s| s.provider == *id);
            let mut c = judge(id, prov, snap, cfg, entry, clock);
            // Its calls are failing: out, whatever the usage says. A
            // provider that is off stays off — that reason is the more
            // specific one, and both keep sessions away.
            if c.health != Health::Off
                && let Some(d) = down.get(id)
                && d.until_ms > clock.at_ms
            {
                c.health = Health::Spent;
                c.reasons.push(format!(
                    "marked down until {}: {}",
                    clock.stamp(d.until_ms).unwrap_or_default(),
                    d.reason
                ));
            }
            // The windows read fine again, but the provider only crossed a
            // limit moments ago: it stays out until they recover.
            if c.health == Health::Ok
                && let Some(h) = held.get(id)
                && held_out(h, snap, cfg.resume_pct)
            {
                c.health = Health::Spent;
                c.held = true;
                c.reasons.push(format!(
                    "held out since {}: it crossed a limit, and is back once a window reads \
                     under {} or starts a new cycle",
                    clock.stamp(h.since_ms).unwrap_or_default(),
                    fmt_pct(cfg.resume_pct)
                ));
            }
            c.rank = order.iter().position(|o| o == id);
            if c.health == Health::Ok && c.rank.is_none() {
                c.reasons
                    .push("not in the order of the schedule entry in force".into());
            }
            c.eligible =
                c.health == Health::Ok && c.rank.is_some() && !c.short && c.model.is_some();
            c
        })
        .collect();
    candidates.sort_by(|a, b| a.provider.cmp(&b.provider));
    let pick = order
        .iter()
        .find_map(|id| candidates.iter().find(|c| &c.provider == id && c.eligible))
        .map(Pick::from);
    Decision {
        at_ms: clock.at_ms,
        local_time: clock.iso.clone(),
        timezone: clock.timezone.clone(),
        schedule: entry.map(|e| e.name.clone()),
        window: entry.map(describe_entry),
        order,
        pick,
        candidates,
    }
}

fn judge(
    id: &str,
    prov: &ArbiterProvider,
    snap: Option<&QuotaSnapshot>,
    cfg: &ArbiterConfig,
    entry: Option<&ScheduleEntry>,
    clock: &Clock,
) -> Candidate {
    let mut c = Candidate {
        provider: id.to_owned(),
        switch_provider: switch_provider(id, prov).to_owned(),
        model: default_model(prov).map(str::to_owned),
        health: Health::Ok,
        short: false,
        held: false,
        eligible: false,
        rank: None,
        reasons: Vec::new(),
        windows: Vec::new(),
    };
    let reject = |c: &mut Candidate, health: Health, reason: String| {
        c.health = health;
        c.reasons.push(reason);
    };
    if prov.enabled == Some(false) {
        reject(
            &mut c,
            Health::Off,
            "disabled in [arbiter.providers.<id>]".into(),
        );
    } else if let Some(err) = snap.and_then(|s| s.error.as_deref()) {
        if is_credential_error(err) {
            reject(&mut c, Health::Off, err.to_owned());
        } else {
            reject(&mut c, Health::Unknown, format!("quota read failed: {err}"));
        }
    } else if snap.is_none_or(|s| s.fetched_at_ms.is_none()) {
        reject(&mut c, Health::Unknown, "no reading yet".into());
    } else if let Some(snap) = snap {
        if snap.stale {
            let old = clock
                .reading_now_ms
                .saturating_sub(snap.fetched_at_ms.unwrap_or(0));
            reject(
                &mut c,
                Health::Unknown,
                format!("stale reading ({} old)", age(old)),
            );
        } else if snap.exhausted {
            reject(
                &mut c,
                Health::Spent,
                "the provider reports the quota as exhausted".into(),
            );
        } else if snap.level == Level::Stop {
            reject(
                &mut c,
                Health::Spent,
                "at the quota stop level (stop_pct)".into(),
            );
        } else if snap.windows.is_empty() {
            reject(&mut c, Health::Unknown, "the reading has no windows".into());
        } else {
            let mut crossed: Vec<String> = Vec::new();
            for w in &snap.windows {
                let limits = limits_for(cfg, entry, id, &w.name);
                let (view, why) = check_window(w, limits);
                if let Some(why) = why {
                    crossed.push(format!("window {}: {}", w.name, why));
                }
                c.windows.push(view);
            }
            if crossed.is_empty() {
                if let Some(reason) = short_reason(snap, cfg, clock.reading_now_ms) {
                    c.short = true;
                    c.reasons.push(reason);
                }
            } else {
                c.health = Health::Spent;
                c.reasons.extend(crossed);
            }
        }
    }
    if c.model.is_none() && prov.enabled != Some(false) {
        c.reasons
            .push("no default-tier model in the allowlist (flagship is manual-only)".into());
    }
    c
}

/// The default-tier model a switch targets, if the allowlist has one.
pub fn default_model(prov: &ArbiterProvider) -> Option<&str> {
    prov.models
        .iter()
        .find(|m| m.tier == ModelTier::Default)
        .map(|m| m.id.as_str())
}

/// The OpenCode provider id a switch on `id` targets.
pub fn switch_provider<'a>(id: &'a str, prov: &'a ArbiterProvider) -> &'a str {
    prov.switch_provider.as_deref().unwrap_or(id)
}

/// The arbiter provider a session on `oc_provider`/`model` belongs to —
/// `(quota id, provider config, allowlist rule)`. `None` when the session
/// is not managed: a provider the arbiter does not know, one that is
/// disabled, or a model outside its allowlist.
pub fn provider_for<'a>(
    cfg: &'a ArbiterConfig,
    oc_provider: &str,
    model: &str,
) -> Option<(&'a str, &'a ArbiterProvider, &'a ModelRule)> {
    cfg.providers.iter().find_map(|(id, prov)| {
        let enabled = prov.enabled != Some(false);
        let known = switch_provider(id, prov) == oc_provider || id == oc_provider;
        let rule = prov.models.iter().find(|m| m.id == model)?;
        (enabled && known).then_some((id.as_str(), prov, rule))
    })
}

fn is_credential_error(err: &str) -> bool {
    err.starts_with("no credential for provider")
}

/// `max_pct` and `min_remaining`, each unless `measure` leaves it out. A
/// limit that cannot be checked from what the window reports is a note,
/// not a failure — unless the config insists on that measure.
fn check_window(w: &WindowStat, limits: Limits) -> (WindowView, Option<String>) {
    let mut notes = Vec::new();
    let why = limit_failure(w, limits, &mut notes);
    let view = WindowView {
        name: w.name.clone(),
        used_pct: w.used_pct,
        used: w.used,
        limit: w.limit,
        remaining: w.remaining,
        unit: w.unit.clone(),
        resets_at_ms: w.resets_at_ms,
        max_pct: limits.max_pct,
        min_remaining: limits.min_remaining.map(|a| amount(a.value, &a.unit)),
        ok: why.is_none(),
        notes,
    };
    (view, why)
}

/// The first limit the window crosses, if any.
fn limit_failure(w: &WindowStat, limits: Limits, notes: &mut Vec<String>) -> Option<String> {
    let reported_unit = || w.unit.as_deref().unwrap_or("no unit");
    if limits.measure != Measure::Remaining
        && let Some(max) = limits.max_pct
        && w.used_pct >= max
    {
        return Some(format!(
            "{} ≥ {} (max_pct)",
            fmt_pct(w.used_pct),
            fmt_pct(max)
        ));
    }
    let min = limits.min_remaining?;
    if limits.measure == Measure::Pct {
        return None;
    }
    let same_unit = w
        .unit
        .as_deref()
        .is_none_or(|u| u.eq_ignore_ascii_case(&min.unit));
    match (w.remaining, same_unit) {
        (Some(left), true) if left < min.value => Some(format!(
            "{} left < {} (min_remaining)",
            amount(left, &min.unit),
            amount(min.value, &min.unit)
        )),
        (Some(_), true) => None,
        (Some(_), false) if limits.measure == Measure::Remaining => Some(format!(
            "reports {}, but min_remaining is in {}",
            reported_unit(),
            min.unit
        )),
        (Some(_), false) => {
            notes.push(format!(
                "min_remaining not checked: the window reports {}, the config asks for {}",
                reported_unit(),
                min.unit
            ));
            None
        }
        (None, _) if limits.measure == Measure::Remaining => {
            Some("measure = remaining, but the window reports no absolute value".into())
        }
        (None, _) => {
            notes.push("min_remaining not checked: the window reports no absolute value".into());
            None
        }
    }
}

/// Why a healthy provider is still not worth moving to: its primary window
/// is about to run dry at the current burn rate.
fn short_reason(snap: &QuotaSnapshot, cfg: &ArbiterConfig, now: i64) -> Option<String> {
    if cfg.min_eta_minutes <= 0.0 {
        return None;
    }
    let left = (snap.eta_ms? - now) as f64 / 60_000.0;
    (0.0..cfg.min_eta_minutes).contains(&left).then(|| {
        format!(
            "about {} left in the primary window at the current burn rate \
             (min_eta_minutes = {})",
            minutes(left),
            num(cfg.min_eta_minutes)
        )
    })
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// Up to two decimals, trailing zeros trimmed: `2.1`, `0.5`, `48.27`, `3`.
pub fn num(v: f64) -> String {
    let text = format!("{v:.2}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".into()
    } else {
        trimmed.to_owned()
    }
}

/// `<value> <unit>`.
pub fn amount(value: f64, unit: &str) -> String {
    format!("{} {}", num(value), unit)
}

fn minutes(m: f64) -> String {
    if m < 1.0 {
        "under a minute".into()
    } else if m < 60.0 {
        format!("{} min", num(m))
    } else {
        format!("{} h", num(m / 60.0))
    }
}

fn age(ms: i64) -> String {
    minutes(ms as f64 / 60_000.0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use pretty_assertions::assert_eq;
    use std::path::Path;

    const NOW: i64 = 1_798_819_200_000; // 2027-01-01T16:00:00Z = 2027-01-01 23:00 WIB
    const RESET: i64 = 1_798_690_000_000;

    fn cfg(text: &str) -> ArbiterConfig {
        Config::parse(text, Path::new("/nowhere/mdrv-oc/config.toml"))
            .unwrap()
            .arbiter
    }

    fn clock(minute: u32, weekday: Weekday) -> Clock {
        Clock::manual(NOW, minute, weekday)
    }

    fn at(hhmm: &str) -> Clock {
        let (h, m) = hhmm.split_once(':').unwrap();
        clock(
            h.parse::<u32>().unwrap() * 60 + m.parse::<u32>().unwrap(),
            Weekday::Fri,
        )
    }

    /// A fresh, healthy reading with one primary window per pair.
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
            })
            .collect();
        s.level = Level::Ok;
        s
    }

    const PROVIDERS: &str = r#"
[arbiter]
enabled = true
timezone = "Asia/Jakarta"

[arbiter.providers.zai-coding-plan]
switch_provider = "zai-coding-sleev"
models = [ { id = "glm-5.3-flash" }, { id = "glm-5.4", tier = "flagship" } ]

[arbiter.providers.zaleris]
models = [ { id = "deepseek-v4.1-flash-1214" } ]

[arbiter.providers.openkodo]
models = [ { id = "deepseek-v4.1-flash-1214" } ]

[arbiter.providers.routerplus]
models = [ { id = "deepseek/deepseek-v4.1-flash-1214" } ]
"#;

    const SCHEDULE: &str = r#"
[[arbiter.schedule]]
name = "weekday-day"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "00:00"
to = "17:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]

[[arbiter.schedule]]
name = "weekday-evening"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "17:00"
to = "07:00"
order = ["zaleris", "zai-coding-plan", "openkodo"]
[arbiter.schedule.thresholds.zaleris.windows.daily]
max_pct = 80

[[arbiter.schedule]]
name = "weekend"
days = ["sat", "sun"]
from = "00:00"
to = "24:00"
order = ["openkodo", "routerplus"]
"#;

    fn full(extra: &str) -> ArbiterConfig {
        cfg(&format!("{PROVIDERS}\n{SCHEDULE}\n{extra}"))
    }

    fn picked(d: &Decision) -> String {
        d.pick.as_ref().map(Pick::model_ref).unwrap_or_default()
    }

    fn reasons<'a>(d: &'a Decision, provider: &str) -> Vec<&'a str> {
        d.candidate(provider)
            .map(|c| c.reasons.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_marked_down_provider_is_skipped_and_says_why() {
        let cfg = full("");
        let snaps = vec![
            snap("zai-coding-plan", &[("5h", 40.0)]),
            snap("zaleris", &[("daily", 20.0)]),
        ];
        let mut down = BTreeMap::new();
        down.insert(
            "zaleris".to_owned(),
            Down {
                at_ms: NOW - 60_000,
                until_ms: NOW + 600_000,
                reason: "upstream limit".into(),
            },
        );
        let d = evaluate_with(&cfg, &at("10:00"), &snaps, &BTreeMap::new(), &down);
        let zaleris = d.candidate("zaleris").unwrap();
        assert_eq!(zaleris.health, Health::Spent);
        assert!(!zaleris.eligible);
        assert!(
            reasons(&d, "zaleris")
                .iter()
                .any(|r| r.contains("marked down until") && r.contains("upstream limit")),
            "{:?}",
            zaleris.reasons
        );
        // The pick falls through to the next healthy provider in the order.
        assert_eq!(picked(&d), "zai-coding-sleev/glm-5.3-flash");

        // An expired mark is forgotten: the provider is judged on its own.
        let mut expired = BTreeMap::new();
        expired.insert(
            "zaleris".to_owned(),
            Down {
                at_ms: NOW - 600_000,
                until_ms: NOW - 1_000,
                reason: "upstream limit".into(),
            },
        );
        let d = evaluate_with(&cfg, &at("10:00"), &snaps, &BTreeMap::new(), &expired);
        assert_eq!(d.candidate("zaleris").unwrap().health, Health::Ok);
    }

    #[test]
    fn a_mark_beats_an_unknown_reading_but_not_being_off() {
        let cfg = full("");
        // No snapshot at all: Unknown on its own, Spent under a mark.
        let mut down = BTreeMap::new();
        down.insert(
            "openkodo".to_owned(),
            Down {
                at_ms: NOW,
                until_ms: NOW + 600_000,
                reason: "api down".into(),
            },
        );
        let d = evaluate_with(&cfg, &at("10:00"), &[], &BTreeMap::new(), &down);
        assert_eq!(d.candidate("openkodo").unwrap().health, Health::Spent);
    }

    #[test]
    fn the_first_healthy_candidate_in_order_is_the_pick() {
        let cfg = full("");
        let snaps = vec![
            snap("zai-coding-plan", &[("5h", 40.0)]),
            snap("zaleris", &[("daily", 10.0)]),
        ];
        let d = evaluate(&cfg, &at("10:00"), &snaps, &BTreeMap::new());
        assert_eq!(d.schedule.as_deref(), Some("weekday-day"));
        assert_eq!(
            picked(&d),
            "zai-coding-sleev/glm-5.3-flash",
            "the switch target is the OpenCode provider id"
        );
        assert_eq!(d.candidate("zaleris").unwrap().rank, Some(1));
        assert_eq!(d.candidate("routerplus").unwrap().health, Health::Unknown);
    }

    #[test]
    fn a_crossed_limit_moves_the_pick_to_the_next_candidate() {
        let cfg = full("[arbiter.providers.zai-coding-plan.windows.5h]\nmax_pct = 95\n");
        let zai = snap("zai-coding-plan", &[("5h", 96.0)]);
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[zai, snap("zaleris", &[("daily", 10.0)])],
            &BTreeMap::new(),
        );
        assert_eq!(picked(&d), "zaleris/deepseek-v4.1-flash-1214");
        let zai = d.candidate("zai-coding-plan").unwrap();
        assert_eq!(zai.health, Health::Spent);
        assert_eq!(zai.reasons, ["window 5h: 96.0% ≥ 95.0% (max_pct)"]);
    }

    #[test]
    fn unconfigured_windows_get_the_default_max_pct() {
        let cfg = full(""); // no windows configured at all
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("zai-coding-plan", &[("5h", 95.0)])],
            &BTreeMap::new(),
        );
        assert_eq!(
            d.candidate("zai-coding-plan").unwrap().health,
            Health::Spent
        );
        assert_eq!(
            d.candidate("zai-coding-plan").unwrap().windows[0].max_pct,
            Some(95.0)
        );
    }

    #[test]
    fn a_schedule_override_applies_only_in_its_window() {
        let cfg = full("");
        let snaps = vec![
            snap("zai-coding-plan", &[("5h", 20.0)]),
            snap("zaleris", &[("daily", 85.0)]),
        ];
        let day = evaluate(&cfg, &at("10:00"), &snaps, &BTreeMap::new());
        assert_eq!(picked(&day), "zai-coding-sleev/glm-5.3-flash");
        assert_eq!(day.candidate("zaleris").unwrap().health, Health::Ok);

        let evening = evaluate(&cfg, &at("18:00"), &snaps, &BTreeMap::new());
        assert_eq!(evening.schedule.as_deref(), Some("weekday-evening"));
        assert_eq!(evening.candidate("zaleris").unwrap().health, Health::Spent);
        assert_eq!(
            reasons(&evening, "zaleris"),
            ["window daily: 85.0% ≥ 80.0% (max_pct)"]
        );
        assert_eq!(picked(&evening), "zai-coding-sleev/glm-5.3-flash");
    }

    #[test]
    fn an_overnight_window_belongs_to_the_day_it_starts_on() {
        let cfg = full("");
        // Friday 17:00–07:00 covers Saturday 03:00 …
        let sat_night = clock(3 * 60, Weekday::Sat);
        assert_eq!(
            schedule_at(&cfg, &sat_night).map(|e| e.name.as_str()),
            Some("weekday-evening")
        );
        // … but not Sunday 03:00 (that would be Saturday's window).
        let sun_night = clock(3 * 60, Weekday::Sun);
        assert_eq!(
            schedule_at(&cfg, &sun_night).map(|e| e.name.as_str()),
            Some("weekend")
        );
        // Friday 16:59 is still the day entry; 17:00 the evening one.
        assert_eq!(
            schedule_at(&cfg, &clock(16 * 60 + 59, Weekday::Fri)).map(|e| e.name.as_str()),
            Some("weekday-day")
        );
        assert_eq!(
            schedule_at(&cfg, &clock(17 * 60, Weekday::Fri)).map(|e| e.name.as_str()),
            Some("weekday-evening")
        );
        // Saturday 10:00 is the weekend entry.
        assert_eq!(
            schedule_at(&cfg, &clock(10 * 60, Weekday::Sat)).map(|e| e.name.as_str()),
            Some("weekend")
        );
    }

    #[test]
    fn parse_hm_accepts_midnight_end() {
        assert_eq!(parse_hm("00:00"), Some(0));
        assert_eq!(parse_hm("17:30"), Some(1050));
        assert_eq!(parse_hm("24:00"), Some(1440));
        assert_eq!(parse_hm("24:01"), None);
        assert_eq!(parse_hm("7:60"), None);
        assert_eq!(parse_hm("nope"), None);
    }

    #[test]
    fn without_an_entry_the_order_falls_back_to_schedule_order() {
        let cfg = full("");
        let order = order_at(&cfg, None);
        assert_eq!(
            order,
            ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
        );
    }

    #[test]
    fn a_provider_left_out_of_the_order_is_not_a_target() {
        let cfg = full("");
        // Weekend order is openkodo → routerplus; zai and zaleris are healthy but unscheduled.
        let snaps = vec![
            snap("zai-coding-plan", &[("5h", 10.0)]),
            snap("zaleris", &[("daily", 10.0)]),
            snap("openkodo", &[("5h", 50.0)]),
        ];
        let d = evaluate(
            &cfg,
            &clock(10 * 60, Weekday::Sat),
            &snaps,
            &BTreeMap::new(),
        );
        assert_eq!(picked(&d), "openkodo/deepseek-v4.1-flash-1214");
        let zai = d.candidate("zai-coding-plan").unwrap();
        assert_eq!(zai.health, Health::Ok);
        assert_eq!(zai.eligible, false);
        assert_eq!(zai.rank, None);
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            ["not in the order of the schedule entry in force"]
        );
    }

    #[test]
    fn no_pick_when_every_candidate_is_out() {
        let cfg = full("");
        let snaps = vec![
            snap("zai-coding-plan", &[("5h", 99.0)]),
            snap("zaleris", &[("daily", 99.0)]),
        ];
        let d = evaluate(&cfg, &at("10:00"), &snaps, &BTreeMap::new());
        assert_eq!(d.pick, None);
    }

    #[test]
    fn absolute_remaining_is_enforced_next_to_the_percentage() {
        let cfg = full(
            "[arbiter.providers.openkodo.windows.5h]\nmax_pct = 95\nmin_remaining = \"0.50 usd\"\n",
        );
        let mut kodo = snap("openkodo", &[("5h", 94.0)]);
        let w = &mut kodo.windows[0];
        w.limit = Some(4.0);
        w.remaining = Some(0.3);
        w.unit = Some("usd".into());
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("zai-coding-plan", &[("5h", 99.0)]), kodo],
            &BTreeMap::new(),
        );
        assert_eq!(d.candidate("openkodo").unwrap().health, Health::Spent);
        assert_eq!(
            reasons(&d, "openkodo"),
            ["window 5h: 0.3 usd left < 0.5 usd (min_remaining)"]
        );
    }

    #[test]
    fn a_limit_that_cannot_be_checked_is_a_note_unless_the_measure_insists() {
        let base =
            "[arbiter.providers.zai-coding-plan.windows.5h]\nmin_remaining = \"500 credits\"\n";
        // Auto: the window reports no absolute value — noted, not failed.
        let cfg = full(base);
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("zai-coding-plan", &[("5h", 10.0)])],
            &BTreeMap::new(),
        );
        let w = &d.candidate("zai-coding-plan").unwrap().windows[0];
        assert!(w.ok);
        assert_eq!(
            w.notes,
            ["min_remaining not checked: the window reports no absolute value"]
        );
        // Remaining: the config insists — failed.
        let cfg = full(&format!("{base}measure = \"remaining\"\n"));
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("zai-coding-plan", &[("5h", 10.0)])],
            &BTreeMap::new(),
        );
        assert_eq!(
            d.candidate("zai-coding-plan").unwrap().health,
            Health::Spent
        );
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            ["window 5h: measure = remaining, but the window reports no absolute value"]
        );
        // Pct: the percentage alone decides, even with a remaining value that would fail.
        let cfg = full(&format!("{base}measure = \"pct\"\n"));
        let mut s = snap("zai-coding-plan", &[("5h", 10.0)]);
        s.windows[0].remaining = Some(1.0);
        s.windows[0].unit = Some("credits".into());
        let d = evaluate(&cfg, &at("10:00"), &[s], &BTreeMap::new());
        assert!(d.candidate("zai-coding-plan").unwrap().eligible);
    }

    #[test]
    fn a_unit_mismatch_is_noted_in_auto_and_fails_in_remaining() {
        let base = "[arbiter.providers.zai-coding-plan.windows.5h]\nmin_remaining = \"0.50 usd\"\n";
        let cfg = full(base);
        let mut s = snap("zai-coding-plan", &[("5h", 10.0)]);
        s.windows[0].remaining = Some(100.0);
        s.windows[0].unit = Some("credits".into());
        let d = evaluate(&cfg, &at("10:00"), &[s.clone()], &BTreeMap::new());
        let w = &d.candidate("zai-coding-plan").unwrap().windows[0];
        assert!(w.ok);
        assert_eq!(
            w.notes,
            ["min_remaining not checked: the window reports credits, the config asks for usd"]
        );
        let cfg = full(&format!("{base}measure = \"remaining\"\n"));
        let d = evaluate(&cfg, &at("10:00"), &[s], &BTreeMap::new());
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            ["window 5h: reports credits, but min_remaining is in usd"]
        );
    }

    #[test]
    fn no_credential_skips_the_provider_without_calling_it_an_error() {
        let cfg = full("");
        let mut rp = QuotaSnapshot::empty("routerplus", "RouterPlus");
        rp.error = Some("no credential for provider routerplus — add it to opencode".into());
        let d = evaluate(&cfg, &at("10:00"), &[rp], &BTreeMap::new());
        let c = d.candidate("routerplus").unwrap();
        assert_eq!(c.health, Health::Off);
        assert!(c.reasons[0].starts_with("no credential for provider"));
        assert_eq!(c.eligible, false);
    }

    #[test]
    fn a_disabled_provider_is_off() {
        let mut cfg = full("");
        cfg.providers.get_mut("routerplus").unwrap().enabled = Some(false);
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("routerplus", &[("pass", 10.0)])],
            &BTreeMap::new(),
        );
        let c = d.candidate("routerplus").unwrap();
        assert_eq!(c.health, Health::Off);
        assert_eq!(c.reasons, ["disabled in [arbiter.providers.<id>]"]);
        // … and its sessions are not managed at all.
        assert!(provider_for(&cfg, "routerplus", "deepseek/deepseek-v4.1-flash-1214").is_none());
    }

    #[test]
    fn stale_and_failed_readings_are_unknown() {
        let cfg = full("");
        let mut stale = snap("zai-coding-plan", &[("5h", 10.0)]);
        stale.stale = true;
        let mut failed = snap("zaleris", &[("daily", 10.0)]);
        failed.error = Some("HTTP 503: upstream down".into());
        let d = evaluate(&cfg, &at("10:00"), &[stale, failed], &BTreeMap::new());
        assert_eq!(
            d.candidate("zai-coding-plan").unwrap().health,
            Health::Unknown
        );
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            ["stale reading (1 min old)"]
        );
        assert_eq!(d.candidate("zaleris").unwrap().health, Health::Unknown);
        assert_eq!(
            reasons(&d, "zaleris"),
            ["quota read failed: HTTP 503: upstream down"]
        );
        assert_eq!(d.pick, None);
    }

    #[test]
    fn exhausted_and_stop_level_are_spent() {
        let cfg = full("");
        let mut exhausted = snap("zai-coding-plan", &[("5h", 10.0)]);
        exhausted.exhausted = true;
        let mut stopped = snap("zaleris", &[("daily", 10.0)]);
        stopped.level = Level::Stop;
        let d = evaluate(&cfg, &at("10:00"), &[exhausted, stopped], &BTreeMap::new());
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            ["the provider reports the quota as exhausted"]
        );
        assert_eq!(
            reasons(&d, "zaleris"),
            ["at the quota stop level (stop_pct)"]
        );
    }

    #[test]
    fn a_held_out_provider_stays_out_until_its_windows_recover() {
        let cfg = full("[arbiter.providers.zai-coding-plan.windows.5h]\nmax_pct = 95\n");
        let mut held = BTreeMap::new();
        held.insert(
            "zai-coding-plan".to_owned(),
            Held {
                since_ms: NOW - 600_000,
                windows: vec![HeldWindow {
                    name: "5h".into(),
                    resets_at_ms: Some(RESET),
                }],
            },
        );
        // Read 90% now (under the limit, over resume_pct): still out.
        let s = snap("zai-coding-plan", &[("5h", 90.0)]);
        let d = evaluate(&cfg, &at("10:00"), std::slice::from_ref(&s), &held);
        let c = d.candidate("zai-coding-plan").unwrap();
        assert_eq!((c.health, c.held), (Health::Spent, true));
        assert!(c.reasons[0].starts_with("held out since"));

        // Under resume_pct (80): back.
        let s = snap("zai-coding-plan", &[("5h", 70.0)]);
        let d = evaluate(&cfg, &at("10:00"), &[s], &held);
        assert!(d.candidate("zai-coding-plan").unwrap().eligible);

        // A new window cycle: back, whatever it reads.
        let mut s = snap("zai-coding-plan", &[("5h", 90.0)]);
        s.windows[0].resets_at_ms = Some(RESET + 1);
        let d = evaluate(&cfg, &at("10:00"), &[s], &held);
        assert!(d.candidate("zai-coding-plan").unwrap().eligible);
    }

    #[test]
    fn a_provider_about_to_run_dry_is_no_target_but_sessions_stay() {
        let cfg = full("");
        let mut s = snap("zai-coding-plan", &[("5h", 70.0)]);
        s.eta_ms = Some(NOW + 5 * 60_000);
        let d = evaluate(&cfg, &at("10:00"), &[s], &BTreeMap::new());
        let c = d.candidate("zai-coding-plan").unwrap();
        assert_eq!(c.health, Health::Ok);
        assert!(c.short);
        assert_eq!(c.eligible, false);
        assert_eq!(
            reasons(&d, "zai-coding-plan"),
            [
                "about 5 min left in the primary window at the current burn rate \
              (min_eta_minutes = 10)"
            ]
        );
        // min_eta_minutes = 0 turns the rule off.
        let mut cfg = cfg;
        cfg.min_eta_minutes = 0.0;
        let d = evaluate(
            &cfg,
            &at("10:00"),
            &[snap("zai-coding-plan", &[("5h", 70.0)])],
            &BTreeMap::new(),
        );
        assert!(d.candidate("zai-coding-plan").unwrap().eligible);
    }

    #[test]
    fn a_flagship_only_provider_is_not_a_target() {
        let mut cfg = full("");
        let rp = cfg.providers.get_mut("routerplus").unwrap();
        rp.models[0].tier = ModelTier::Flagship;
        let d = evaluate(
            &cfg,
            &clock(10 * 60, Weekday::Sat),
            &[snap("routerplus", &[("pass", 10.0)])],
            &BTreeMap::new(),
        );
        let c = d.candidate("routerplus").unwrap();
        assert_eq!(c.health, Health::Ok);
        assert_eq!(c.model, None);
        assert_eq!(
            c.reasons,
            ["no default-tier model in the allowlist (flagship is manual-only)"]
        );
        assert_eq!(
            d.pick, None,
            "openkodo has no reading, routerplus is flagship-only"
        );
    }

    #[test]
    fn provider_for_maps_a_session_to_its_provider_and_rule() {
        let cfg = full("");
        let (id, _, rule) = provider_for(&cfg, "zai-coding-sleev", "glm-5.3-flash").unwrap();
        assert_eq!(
            (id, rule.id.as_str(), &rule.tier),
            ("zai-coding-plan", "glm-5.3-flash", &ModelTier::Default)
        );
        let (_, _, rule) = provider_for(&cfg, "zai-coding-sleev", "glm-5.4").unwrap();
        assert_eq!(rule.tier, ModelTier::Flagship);
        // The quota id is accepted too, for a server that canonicalizes.
        assert!(provider_for(&cfg, "zaleris", "deepseek-v4.1-flash-1214").is_some());
        // Unknown provider, or a model outside the allowlist: unmanaged.
        assert!(provider_for(&cfg, "anthropic", "claude-x").is_none());
        assert!(provider_for(&cfg, "zai-coding-sleev", "glm-5.3").is_none());
    }

    #[test]
    fn the_clock_reads_the_configured_zone() {
        let cfg = cfg("[arbiter]\ntimezone = \"Asia/Jakarta\"\n");
        // 2027-01-01T16:00:00Z is 2027-01-01 23:00 WIB, a Friday.
        let c = Clock::at(&cfg, NOW).unwrap();
        assert_eq!(c.minute, 23 * 60);
        assert_eq!(c.weekday, Weekday::Fri);
        assert_eq!(c.timezone, "Asia/Jakarta");
        assert!(c.iso.starts_with("2027-01-01T23:00:00+07:00"), "{}", c.iso);
        assert_eq!(c.stamp(NOW).as_deref(), Some("2027-01-01 23:00"));
    }

    #[test]
    fn numbers_print_without_needless_zeros() {
        assert_eq!(num(2.1), "2.1");
        assert_eq!(num(0.5), "0.5");
        assert_eq!(num(48.268_811), "48.27");
        assert_eq!(num(3.0), "3");
        assert_eq!(num(100.0), "100");
        assert_eq!(num(0.0), "0");
        assert_eq!(amount(0.5, "usd"), "0.5 usd");
    }
}
