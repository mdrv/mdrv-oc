// ===========================================================================
// quota/format.rs — the text designs: templates that turn a snapshot into
// what a human or an agent reads.
//
// Four named templates ship with defaults and can be overridden in
// `[quota.format]` or with `--template`:
//
//   line    one badge for a status bar or a shell prompt
//   detail  the multi-line report of `quota status`
//   warn    the steering note a running agent receives at the warn threshold
//   stop    the note sent when the quota is (about to be) gone
//
// Placeholders are `{name}` (`{{` and `}}` are literal braces). Some carry
// their own leading separator and are empty when they do not apply
// (`{reset_in}`, `{stale}`, `{error}`, `{plan}`), so a template never ends
// in a dangling " · ". Colour is decided by the caller (is stdout a
// terminal?), never by a template.
// ===========================================================================

use super::snapshot::{Level, QuotaSnapshot, Sample, WindowStat};

pub const DEFAULT_LINE: &str = "{label} {mark}{shares}{stale}{error}";

pub const DEFAULT_DETAIL: &str =
    "{label} ({provider}) · {status}{plan}\n{windows}{burn}{warnings}{ago}{stale}{error}";

pub const DEFAULT_WARN: &str = "⚠ {label} quota is at {pct}{reset_in}: about to run out. Wrap up now — finish the step you are on, write a short handoff note (state, next steps), then stop and wait for the quota to reset instead of starting new work.";

pub const DEFAULT_STOP: &str = "⏹ {label} quota is {exhausted} ({pct}). Stop now: no further tool calls or edits. Leave the work in a consistent state and report what is done and what remains.";

/// Sent once to a session the guard stopped, when the provider is back
/// under `warn_pct` again.
pub const DEFAULT_RESUME: &str = "✅ {label} quota is back ({pct} used, resets {reset_in}). You may continue where you left off.";

/// Sent when the guard routes a session to another provider; `{target}`
/// comes from the route rule, not the snapshot.
pub const DEFAULT_ROUTE: &str =
    "🔀 {label} quota is at {pct} — your model was switched to {target}. Continue the work there.";

/// Sent when the arbiter switches a session to the model it picked.
/// `{from}`, `{to}`, `{reason}` and `{schedule}` come from the arbiter, the
/// rest from the snapshot of the provider the session is leaving.
pub const DEFAULT_SWITCH: &str = "🔀 mdrv-oc arbiter: your model was switched from {from} to {to} ({reason}). Continue the work there.";

/// Every placeholder a template may use.
pub const PLACEHOLDERS: &[&str] = &[
    "label",
    "provider",
    "status",
    "mark",
    "plan",
    "pct",
    "shares",
    "bar",
    "used",
    "limit",
    "unit",
    "reset",
    "reset_in",
    "rate",
    "eta",
    "burn",
    "ago",
    "stale",
    "error",
    "exhausted",
    "target",
    "from",
    "to",
    "reason",
    "schedule",
    "windows",
    "warnings",
];

const RESET: &str = "\x1b[0m";

enum Piece<'a> {
    Text(&'a str),
    Placeholder(&'a str),
}

/// Split a template into literal text and `{placeholder}` pieces.
fn pieces(template: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let bytes = template.as_bytes();
    let mut text_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match bytes[i] {
            b'{' if bytes.get(i + 1) == Some(&b'{') => Some("{"),
            b'}' if bytes.get(i + 1) == Some(&b'}') => Some("}"),
            _ => None,
        };
        if let Some(literal) = escaped {
            pieces.push(Piece::Text(&template[text_start..i]));
            pieces.push(Piece::Text(literal));
            i += 2;
            text_start = i;
            continue;
        }
        if bytes[i] == b'{' {
            match template[i..].find('}') {
                Some(end) => {
                    pieces.push(Piece::Text(&template[text_start..i]));
                    pieces.push(Piece::Placeholder(&template[i + 1..i + end]));
                    i += end + 1;
                    text_start = i;
                    continue;
                }
                // An unterminated `{` is literal text.
                None => break,
            }
        }
        i += 1;
        while !template.is_char_boundary(i) {
            i += 1;
        }
    }
    pieces.push(Piece::Text(&template[text_start..]));
    pieces
}

/// Render `template` for `snap`. Unknown placeholders are copied through
/// verbatim so a typo is seen rather than silently blanked.
pub fn render(template: &str, snap: &QuotaSnapshot, now: i64, colour: bool) -> String {
    render_with(template, snap, now, colour, &[])
}

/// Like [`render`], with extra `name → value` placeholders (used for
/// `{target}` in route messages). Extras win over the snapshot.
pub fn render_with(
    template: &str,
    snap: &QuotaSnapshot,
    now: i64,
    colour: bool,
    extra: &[(&str, &str)],
) -> String {
    pieces(template)
        .into_iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.to_owned(),
            Piece::Placeholder(name) => {
                if let Some((_, value)) = extra.iter().find(|(n, _)| *n == name) {
                    value.to_string()
                } else {
                    expand(name, snap, now, colour)
                }
            }
        })
        .collect()
}

/// Reject a template that uses a placeholder nobody defines.
pub fn validate(template: &str) -> std::result::Result<(), String> {
    for piece in pieces(template) {
        if let Piece::Placeholder(name) = piece
            && !PLACEHOLDERS.contains(&name)
        {
            let known: Vec<String> = PLACEHOLDERS.iter().map(|p| format!("{{{p}}}")).collect();
            return Err(format!(
                "unknown placeholder {{{name}}} (known: {})",
                known.join(" ")
            ));
        }
    }
    Ok(())
}

fn expand(name: &str, s: &QuotaSnapshot, now: i64, colour: bool) -> String {
    let primary = s.primary();
    let paint = |text: String| {
        if colour { paint(text, s.level) } else { text }
    };
    match name {
        "label" => s.label.clone(),
        "provider" => s.provider.clone(),
        "status" => s.level.to_string(),
        "plan" => s
            .plan
            .as_deref()
            .map(|p| format!(" · {p}"))
            .unwrap_or_default(),
        "mark" => match s.level {
            Level::Ok => "",
            Level::Warn => "⚠ ",
            Level::Stop => "⏹ ",
            // Nothing to show a number for: say why.
            Level::Unknown if primary.is_none() && s.error.is_some() => "✖ ",
            Level::Unknown if primary.is_none() => "… ",
            Level::Unknown => "",
        }
        .to_owned(),
        "pct" => primary
            .map(|w| paint(fmt_pct(w.used_pct)))
            .unwrap_or_default(),
        "bar" => primary
            .map(|w| format!("{} ", bar(w.used_pct)))
            .unwrap_or_default(),
        "used" => primary
            .and_then(|w| w.used)
            .map(fmt_amount)
            .unwrap_or_default(),
        "limit" => primary
            .and_then(|w| w.limit)
            .map(fmt_amount)
            .unwrap_or_default(),
        "unit" => primary.and_then(|w| w.unit.clone()).unwrap_or_default(),
        "reset" => primary
            .and_then(|w| w.resets_at_ms)
            .map(|ms| fmt_when(ms, now))
            .unwrap_or_default(),
        "reset_in" => primary
            .and_then(|w| w.resets_at_ms)
            .map(|ms| format!(" · resets {}", fmt_until(ms, now)))
            .unwrap_or_default(),
        "ago" => match s.fetched_at_ms {
            None => "never fetched".to_owned(),
            Some(at) => format!("fetched {} ago", fmt_duration(now - at)),
        },
        "stale" => {
            if s.stale && primary.is_some() {
                " · stale".to_owned()
            } else {
                String::new()
            }
        }
        // With a window beside it the failure is a suffix; alone it is the
        // whole message after `{mark}`'s `✖ `.
        "error" => s
            .error
            .as_deref()
            .map(|e| {
                if primary.is_some() {
                    format!(" · {e}")
                } else {
                    e.to_owned()
                }
            })
            .unwrap_or_default(),
        "exhausted" => if s.exhausted { "exhausted" } else { "used up" }.to_owned(),
        // The burn rate and when the window is full at that pace; all
        // three are empty until two readings sit five minutes apart.
        "rate" => s
            .burn_pct_per_hour
            .map(|r| format!("{r:.1}%/h"))
            .unwrap_or_default(),
        "eta" => s
            .eta_ms
            .map(|eta| fmt_until(now + eta, now))
            .unwrap_or_default(),
        "burn" => match (s.burn_pct_per_hour, s.eta_ms) {
            (Some(rate), Some(eta)) => format!(
                "  burning {rate:.1}%/h · full {}\n",
                fmt_until(now + eta, now)
            ),
            _ => String::new(),
        },
        "warnings" => s
            .warnings
            .iter()
            .map(|w| format!("  ⚠ {w}\n"))
            .collect::<String>(),
        "windows" => render_windows(s, now, colour),
        "shares" => render_shares(s, now, colour),
        _ => format!("{{{name}}}"),
    }
}

/// The `{shares}` expansion: the windows the one-line badge shows — the
/// primary, plus whatever the spec marks `display = true` — one segment
/// each, ` | `-joined. A single window keeps the classic shape
/// (`0.0% · resets in 4h00m`, no name); several name themselves
/// (`5h 0.0% · resets in 4h00m | 7d 2.3% · resets in 3d05h`). Painted by
/// each window's own level, so one share can warn while the other is fine.
fn render_shares(s: &QuotaSnapshot, now: i64, colour: bool) -> String {
    let shown: Vec<&WindowStat> = s
        .windows
        .iter()
        .filter(|w| w.primary || w.display)
        .collect();
    let name_them = shown.len() > 1;
    shown
        .iter()
        .map(|w| {
            let mut seg = if name_them {
                format!("{} ", w.name)
            } else {
                String::new()
            };
            seg.push_str(&fmt_pct(w.used_pct));
            if let Some(ms) = w.resets_at_ms {
                seg.push_str(&format!(" · resets {}", fmt_until(ms, now)));
            }
            // One window behaves exactly like the old `{pct}{reset_in}`:
            // painted by the snapshot's level.
            let level = if name_them { w.level } else { s.level };
            if colour { paint(seg, level) } else { seg }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// `97.0%`, `94.4%` — always one decimal, so numbers line up.
pub fn fmt_pct(pct: f64) -> String {
    format!("{pct:.1}%")
}

/// `1500`, `1.5` — amounts print without a needless `.0`.
pub fn fmt_amount(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round())
    } else {
        // Micro-credit scales produce long float tails (6.789911999…);
        // four decimals is plenty for a status line.
        let s = format!("{value:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Ten cells, rounded down: `███████░░░`. The last empty cell stays until
/// the quota really is gone.
pub fn bar(pct: f64) -> String {
    let filled = (pct / 10.0).floor().clamp(0.0, 10.0) as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled))
}

/// `42s`, `3m04s`, `3h12m`, `2d05h` — the two units that matter.
pub fn fmt_duration(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    if secs < 60 {
        return format!("{secs}s");
    }
    let (mins, secs) = (secs / 60, secs % 60);
    if mins < 60 {
        return format!("{mins}m{secs:02}s");
    }
    let (hours, mins) = (mins / 60, mins % 60);
    if hours < 24 {
        return format!("{hours}h{mins:02}m");
    }
    let (days, hours) = (hours / 24, hours % 24);
    format!("{days}d{hours:02}h")
}

/// `in 3h12m`, or `now` once the reset time has passed.
pub fn fmt_until(target_ms: i64, now: i64) -> String {
    let diff = target_ms - now;
    if diff <= 0 {
        "now".to_owned()
    } else {
        format!("in {}", fmt_duration(diff))
    }
}

/// `HH:MM` when the moment is within a day, `YYYY-MM-DD` when it is
/// further off: a clock is noise next to "in 364d23h" (OpenKodo's yearly
/// plan window showed it).
pub fn fmt_when(ms: i64, now: i64) -> String {
    if (ms - now).abs() > 48 * 3_600_000 {
        match jiff::Timestamp::from_millisecond(ms) {
            Ok(ts) => ts
                .to_zoned_datetime(jiff::ZonedDateTime::now().time_zone().clone())
                .strftime("%Y-%m-%d")
                .to_string(),
            Err(_) => "????-??-??".to_owned(),
        }
    } else {
        fmt_clock(ms)
    }
}

/// Local wall-clock `HH:MM:SS` of an epoch-millisecond stamp.
pub fn fmt_clock_secs(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts
            .to_zoned_datetime(jiff::ZonedDateTime::now().time_zone().clone())
            .strftime("%H:%M:%S")
            .to_string(),
        Err(_) => "??:??:??".to_owned(),
    }
}

/// A compact sparkline of reading percentages, 0–100 fixed scale, at most
/// `width` columns. More samples than columns are bucketed by peak so a
/// spike is never averaged away.
pub fn sparkline(samples: &[Sample], width: usize) -> String {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if samples.is_empty() || width == 0 {
        return String::new();
    }
    let n = samples.len();
    let cols = width.min(n);
    let mut out = String::new();
    for col in 0..cols {
        let start = col * n / cols;
        let end = (((col + 1) * n / cols).max(start + 1)).min(n);
        let peak = samples[start..end]
            .iter()
            .map(|s| s.pct)
            .fold(f64::NEG_INFINITY, f64::max);
        let level = ((peak.clamp(0.0, 100.0) / 100.0) * 7.0).round() as usize;
        out.push(LEVELS[level.min(7)]);
    }
    out
}

/// Local wall-clock `HH:MM` of an epoch-millisecond stamp.
pub fn fmt_clock(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts
            .to_zoned_datetime(jiff::ZonedDateTime::now().time_zone().clone())
            .strftime("%H:%M")
            .to_string(),
        Err(_) => "??:??".to_owned(),
    }
}

/// Colour by level; `Ok` stays plain so a quiet quota does not glow.
fn paint(text: String, level: Level) -> String {
    let code = match level {
        Level::Ok => return text,
        Level::Warn => "\x1b[33m",
        Level::Stop => "\x1b[1;31m",
        Level::Unknown => "\x1b[2m",
    };
    format!("{code}{text}{RESET}")
}

/// One line per window, each ending in a newline so `{windows}` can sit on
/// its own line:
/// `  5h    97.0%  █████████░  used 1500 / 3000 credits · resets 14:23 (in 1h02m)`
fn render_windows(s: &QuotaSnapshot, now: i64, colour: bool) -> String {
    let width = s.windows.iter().map(|w| w.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for w in &s.windows {
        // Pad first, colour after: the escape codes must not count as width.
        let bare = fmt_pct(w.used_pct);
        let pad = " ".repeat(6usize.saturating_sub(bare.chars().count()));
        let pct = format!("{pad}{}", if colour { paint(bare, w.level) } else { bare });
        out.push_str(&format!(
            "  {:<width$}  {pct}  {}  ",
            w.name,
            bar(w.used_pct)
        ));
        let mut parts = Vec::new();
        if let (Some(used), Some(limit)) = (w.used, w.limit) {
            parts.push(format!(
                "used {} / {}{}",
                fmt_amount(used),
                fmt_amount(limit),
                w.unit
                    .as_deref()
                    .map(|u| format!(" {u}"))
                    .unwrap_or_default()
            ));
        }
        if let Some(ms) = w.resets_at_ms {
            parts.push(format!(
                "resets {} ({})",
                fmt_when(ms, now),
                fmt_until(ms, now)
            ));
        }
        out.push_str(&parts.join(" · "));
        out.push('\n');
    }
    out
}

/// The default `line` badge — what a status bar shows.
pub fn line(snap: &QuotaSnapshot, now: i64, colour: bool) -> String {
    render(DEFAULT_LINE, snap, now, colour)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    use super::super::snapshot::WindowStat;

    fn snap(level: Level, pct: f64, resets_at_ms: Option<i64>) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty("zai-coding-plan", "GLM");
        s.level = level;
        s.stale = false;
        s.plan = Some("lite".into());
        s.fetched_at_ms = Some(1_000_000);
        s.windows = vec![WindowStat {
            name: "5h".into(),
            used_pct: pct,
            used: Some(1500.0),
            limit: Some(3000.0),
            remaining: Some(1500.0),
            unit: Some("credits".into()),
            resets_at_ms,
            primary: true,
            level,
            display: false,
        }];
        s
    }

    #[test]
    fn line_badge_shapes() {
        let now = 1_000_000;
        let ok = snap(Level::Ok, 7.0, Some(now + 3 * 3_600_000 + 12 * 60_000));
        assert_eq!(line(&ok, now, false), "GLM 7.0% · resets in 3h12m");
        let warn = snap(Level::Warn, 97.0, Some(now - 1));
        assert_eq!(line(&warn, now, false), "GLM ⚠ 97.0% · resets now");
        let mut stale = snap(Level::Stop, 99.5, None);
        stale.stale = true;
        assert_eq!(line(&stale, now, false), "GLM ⏹ 99.5% · stale");
        let mut failing = QuotaSnapshot::empty("zaleris", "Zaleris");
        failing.mark_failed("HTTP 401: bad key".into(), now, 60);
        assert_eq!(line(&failing, now, false), "Zaleris ✖ HTTP 401: bad key");
        // Numbers kept from the last good read, with the failure beside them.
        let mut kept = snap(Level::Unknown, 7.0, None);
        kept.mark_failed("HTTP 429: slow down".into(), now + 30_000, 60);
        assert_eq!(
            line(&kept, now + 30_000, false),
            "GLM 7.0% · HTTP 429: slow down"
        );
        let unknown = QuotaSnapshot::empty("kodo", "Kodo");
        assert_eq!(line(&unknown, now, false), "Kodo … ");
    }

    #[test]
    fn the_badge_shares_every_display_window() {
        let now = 1_000_000;
        let mut s = snap(Level::Ok, 7.0, Some(now + 3 * 3_600_000 + 12 * 60_000));
        s.windows.push(WindowStat {
            name: "7d".into(),
            used_pct: 2.3,
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            resets_at_ms: Some(now + 3 * 86_400_000 + 5 * 3_600_000),
            primary: false,
            level: Level::Ok,
            display: true,
        });
        // Two display-worthy windows name themselves.
        assert_eq!(
            line(&s, now, false),
            "GLM 5h 7.0% · resets in 3h12m | 7d 2.3% · resets in 3d05h"
        );
        // Hidden again, the badge keeps the classic single-window shape.
        s.windows[1].display = false;
        assert_eq!(line(&s, now, false), "GLM 7.0% · resets in 3h12m");
    }

    #[test]
    fn colour_is_the_callers_choice() {
        let warn = snap(Level::Warn, 97.0, None);
        assert_eq!(line(&warn, 1_000_000, true), "GLM ⚠ \x1b[33m97.0%\x1b[0m");
        let ok = snap(Level::Ok, 7.0, None);
        assert_eq!(line(&ok, 1_000_000, true), "GLM 7.0%");
        let detail = render("{windows}", &warn, 1_000_000, true);
        assert_eq!(
            detail,
            "  5h   \x1b[33m97.0%\x1b[0m  █████████░  used 1500 / 3000 credits\n"
        );
    }

    #[test]
    fn numbers_durations_and_clocks() {
        assert_eq!(fmt_pct(7.0), "7.0%");
        assert_eq!(fmt_pct(94.4), "94.4%");
        assert_eq!(fmt_amount(1500.0), "1500");
        assert_eq!(fmt_amount(1.5), "1.5");
        assert_eq!(fmt_amount(6.789_911_999_999_999), "6.7899");
        // a clock nearby, a date far away
        let now = 1_798_675_200_000;
        assert!(fmt_when(now + 3_600_000, now).contains(':'));
        let far = fmt_when(now + 7 * 86_400_000, now);
        assert_eq!(far.len(), 10, "{far}");
        assert!(far.starts_with("20"), "{far}");
        // sparkline: fixed 0–100 scale, peak per bucket, capped width
        let sample = |pct| Sample {
            at_ms: 0,
            pct,
            resets_at_ms: None,
        };
        assert_eq!(sparkline(&[], 10), "");
        assert_eq!(sparkline(&[sample(0.0)], 10), "▁");
        assert_eq!(sparkline(&[sample(100.0)], 10), "█");
        assert_eq!(sparkline(&[sample(0.0), sample(100.0)], 10), "▁█");
        assert_eq!(sparkline(&[sample(0.0), sample(50.0), sample(0.0)], 1), "▅");
        assert_eq!(bar(0.0), "░░░░░░░░░░");
        assert_eq!(bar(97.0), "█████████░");
        assert_eq!(bar(150.0), "██████████");
        assert_eq!(fmt_duration(42_000), "42s");
        assert_eq!(fmt_duration(3 * 60_000), "3m00s");
        assert_eq!(fmt_duration(3 * 60_000 + 4_000), "3m04s");
        assert_eq!(fmt_duration(3 * 3_600_000 + 12 * 60_000), "3h12m");
        assert_eq!(fmt_duration(2 * 86_400_000 + 5 * 3_600_000), "2d05h");
        assert_eq!(fmt_until(1_000_000 + 60_000, 1_000_000), "in 1m00s");
        assert_eq!(fmt_until(999_999, 1_000_000), "now");
    }

    #[test]
    fn templates_validate_and_render_end_to_end() {
        for t in [
            DEFAULT_LINE,
            DEFAULT_DETAIL,
            DEFAULT_WARN,
            DEFAULT_STOP,
            DEFAULT_RESUME,
            DEFAULT_ROUTE,
        ] {
            validate(t).unwrap();
        }
        assert_eq!(
            validate("{label} {nope}").unwrap_err(),
            "unknown placeholder {nope} (known: {label} {provider} {status} {mark} {plan} {pct} {shares} {bar} {used} {limit} {unit} {reset} {reset_in} {rate} {eta} {burn} {ago} {stale} {error} {exhausted} {target} {from} {to} {reason} {schedule} {windows} {warnings})"
        );
        assert!(
            validate("{open").is_ok(),
            "an unterminated brace is literal text"
        );
        let now = 1_000_000;
        let s = snap(Level::Warn, 97.0, Some(now + 3_600_000));
        let text = render(DEFAULT_DETAIL, &s, now, false);
        let want = format!(
            "GLM (zai-coding-plan) · warn · lite\n  5h   97.0%  █████████░  used 1500 / 3000 credits · resets {} (in 1h00m)\nfetched 0s ago",
            fmt_clock(now + 3_600_000)
        );
        assert_eq!(text, want);
        let text = render(DEFAULT_WARN, &s, now, false);
        assert!(
            text.starts_with("⚠ GLM quota is at 97.0% · resets in 1h00m: about to run out."),
            "{text}"
        );
        let text = render(DEFAULT_STOP, &s, now, false);
        assert!(
            text.starts_with("⏹ GLM quota is used up (97.0%). Stop now:"),
            "{text}"
        );
        assert_eq!(
            render("{{\"ok\": true}} {label}", &s, now, false),
            "{\"ok\": true} GLM"
        );
        assert_eq!(render("café {label} ☃", &s, now, false), "café GLM ☃");
        assert_eq!(render("{unknown}", &s, now, false), "{unknown}");
        assert_eq!(
            render(
                "{used}/{limit} {unit} {reset} {bar}{provider} {status}",
                &s,
                now,
                false
            ),
            format!(
                "1500/3000 credits {} █████████░ zai-coding-plan warn",
                fmt_clock(now + 3_600_000)
            )
        );
    }

    #[test]
    fn route_templates_get_the_target() {
        let snap = snap(Level::Warn, 50.0, None);
        let text = render_with(
            "{label} → {target} at {pct}",
            &snap,
            1_000_000,
            false,
            &[("target", "zaleris/deepseek-v4.1-flash-1214")],
        );
        assert_eq!(text, "GLM → zaleris/deepseek-v4.1-flash-1214 at 50.0%");
        // Without extras the placeholder copies through verbatim — a typo
        // is seen, not silently blanked.
        assert_eq!(render("{target}", &snap, 1_000_000, false), "{target}");
    }

    #[test]
    fn windows_line_without_used_limit_or_reset() {
        let mut s = QuotaSnapshot::empty("openkodo", "Kodo");
        s.windows = vec![WindowStat {
            name: "7d".into(),
            used_pct: 38.6,
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            resets_at_ms: None,
            primary: false,
            level: Level::Ok,
            display: false,
        }];
        assert_eq!(
            render("{windows}", &s, 0, false),
            "  7d   38.6%  ███░░░░░░░  \n"
        );
    }

    /// A window that did not resolve must stay visible, or a broken spec
    /// would quietly under-report.
    #[test]
    fn warnings_render_one_line_each() {
        let mut s = QuotaSnapshot::empty("openkodo", "Kodo");
        s.warnings = vec!["window 5h: no element matched data.limits".into()];
        assert_eq!(
            render("{warnings}", &s, 0, false),
            "  ⚠ window 5h: no element matched data.limits\n"
        );
        s.warnings.clear();
        assert_eq!(render("{warnings}", &s, 0, false), "");
    }

    #[test]
    fn burn_placeholders_say_nothing_until_there_is_a_rate() {
        let now = 1_000_000;
        let mut s = snap(Level::Ok, 50.0, Some(1_704_000_000_000));
        assert_eq!(render("{rate}|{eta}|{burn}", &s, now, false), "||");
        s.burn_pct_per_hour = Some(60.0);
        s.eta_ms = Some(3_000_000);
        assert_eq!(
            render("{rate}|{eta}|{burn}", &s, now, false),
            "60.0%/h|in 50m00s|  burning 60.0%/h · full in 50m00s\n"
        );
    }
}
