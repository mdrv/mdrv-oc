// ===========================================================================
// quota/source.rs — where quota snapshots come from.
//
// A *source* is either a declarative spec (`Spec`, built-in or the user's)
// or a command plugin: any program — in practice `bun` running a TypeScript
// file — that prints one `QuotaSnapshot` as JSON. Both end as the same
// snapshot, so everything downstream (status, formatting, the guard, the
// JSON contract for other tools) never learns which kind it is dealing with.
//
// `refresh` fetches outside the store lock (network, up to a timeout each)
// and only takes the lock to merge the results.
// ===========================================================================

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::schedule::now_ms;

use super::credential;
use super::format;
use super::snapshot::{QuotaSnapshot, SCHEMA, Store, WindowStat};
use super::spec::{Parsed, Spec};

#[derive(Debug, Clone)]
pub enum Source {
    /// Boxed: a spec is a few hundred bytes and sources live in a list.
    Spec(Box<Spec>),
    Command(CommandSource),
}

/// `[quota.commands.<id>]`: a program that prints a snapshot.
#[derive(Debug, Clone)]
pub struct CommandSource {
    pub id: String,
    pub label: String,
    pub command: Vec<String>,
    pub interval_secs: Option<u64>,
}

impl Source {
    pub fn id(&self) -> &str {
        match self {
            Source::Spec(spec) => &spec.id,
            Source::Command(c) => &c.id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Source::Spec(spec) => &spec.label,
            Source::Command(c) => &c.label,
        }
    }

    fn aliases(&self) -> &[String] {
        match self {
            Source::Spec(spec) => &spec.aliases,
            Source::Command(_) => &[],
        }
    }

    /// The interval the source itself asks for, if any.
    pub fn interval_secs(&self) -> Option<u64> {
        match self {
            Source::Spec(spec) => spec.interval_secs,
            Source::Command(c) => c.interval_secs,
        }
    }
}

/// Every source in effect: built-in specs, then the spec directory (a file
/// with a built-in's id replaces it), then `[quota.commands.*]`; sources
/// disabled through `[quota.providers.<id>]` are left out.
pub fn load(cfg: &Config, config_path: &Path) -> Result<Vec<Source>> {
    let dir = cfg.spec_dir(config_path);
    let mut by_id: std::collections::BTreeMap<String, Source> = Default::default();
    for spec in super::spec::load_builtins()? {
        by_id.insert(spec.id.clone(), Source::Spec(Box::new(spec)));
    }
    if dir.is_dir() {
        let mut files: Vec<_> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "toml"))
            .collect();
        files.sort();
        for path in files {
            let text = std::fs::read_to_string(&path)?;
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("spec")
                .to_owned();
            let mut spec = Spec::parse(&text, &name)?;
            spec.defined_in = Some(path.clone());
            by_id.insert(spec.id.clone(), Source::Spec(Box::new(spec)));
        }
    }
    for (id, plugin) in &cfg.quota.commands {
        by_id.insert(
            id.clone(),
            Source::Command(CommandSource {
                id: id.clone(),
                label: plugin.label.clone().unwrap_or_else(|| id.clone()),
                command: plugin.command.clone(),
                interval_secs: plugin.interval_secs,
            }),
        );
    }
    let disabled = |source: &Source| {
        let settings = cfg.quota.providers.get(source.id());
        settings.and_then(|s| s.enabled) == Some(false)
    };
    Ok(by_id
        .into_values()
        .filter(|source| !disabled(source))
        .collect())
}

/// The sources the user asked for by id, alias or an unambiguous prefix of
/// the id; an empty list means all of them.
pub fn select<'a>(sources: &'a [Source], wanted: &[String]) -> Result<Vec<&'a Source>> {
    if wanted.is_empty() {
        return Ok(sources.iter().collect());
    }
    let mut out: Vec<&Source> = Vec::new();
    for query in wanted {
        let exact: Vec<&Source> = sources
            .iter()
            .filter(|s| s.id() == query.as_str() || s.aliases().iter().any(|a| a == query))
            .collect();
        let found = match exact.len() {
            1 => exact[0],
            0 => {
                let prefixed: Vec<&Source> = sources
                    .iter()
                    .filter(|s| s.id().starts_with(query.as_str()))
                    .collect();
                match prefixed.len() {
                    1 => prefixed[0],
                    0 => {
                        return Err(Error::NotFound {
                            what: "quota source",
                            query: format!(
                                "{query} (known: {})",
                                sources
                                    .iter()
                                    .map(|s| s.id().to_owned())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        });
                    }
                    _ => {
                        return Err(Error::Ambiguous {
                            what: "quota source",
                            query: query.clone(),
                            matches: prefixed.iter().map(|s| s.id().to_owned()).collect(),
                        });
                    }
                }
            }
            _ => {
                return Err(Error::Ambiguous {
                    what: "quota source",
                    query: query.clone(),
                    matches: exact.iter().map(|s| s.id().to_owned()).collect(),
                });
            }
        };
        if !out.iter().any(|s| s.id() == found.id()) {
            out.push(found);
        }
    }
    Ok(out)
}

/// One read of one source; never fails — a problem becomes the snapshot's
/// `error` so a dead provider never hides the others.
pub fn fetch(source: &Source, cfg: &Config, use_server: bool) -> Fetched {
    let reading = match source {
        Source::Spec(spec) => fetch_spec(spec, use_server),
        Source::Command(plugin) => run_plugin(plugin),
    };
    finish(
        source.id(),
        source.label(),
        reading,
        cfg,
        source.interval_secs(),
    )
}

/// `quota test`: what a spec makes of a recorded response — the reading a
/// fetch would produce, minus the request. Without a body the provider is
/// asked for real, so a spec can be tried before it is installed.
pub fn test(spec: &Spec, http_status: u16, body: Option<&str>, cfg: &Config) -> QuotaSnapshot {
    let reading = match body {
        Some(body) => interpret(spec, http_status, body),
        None => fetch_spec(spec, true),
    };
    finish(&spec.id, &spec.label, reading, cfg, spec.interval_secs).snap
}

/// Turn one reading (or its failure) into a classified snapshot.
fn finish(
    id: &str,
    label: &str,
    reading: std::result::Result<Reading, String>,
    cfg: &Config,
    interval_hint: Option<u64>,
) -> Fetched {
    let now = now_ms();
    let mut snap = QuotaSnapshot::empty(id, label);
    reading
        .map(|r| r.apply_to(&mut snap, now))
        .unwrap_or_else(|message| {
            snap.error = Some(message);
            snap.error_at_ms = Some(now);
        });
    let interval_secs = cfg.quota.interval_secs_or(id, interval_hint);
    snap.classify(&cfg.quota.thresholds(id), interval_secs, now);
    apply_show_windows(&mut snap, cfg);
    Fetched {
        snap,
        interval_secs,
    }
}

/// `[quota.providers.<id>] show_windows`: the one-line badge shows exactly
/// these windows, primary included or not. Absent, a snapshot keeps what
/// its spec declared: the primary plus anything marked `display = true`.
fn apply_show_windows(snap: &mut QuotaSnapshot, cfg: &Config) {
    let Some(wanted) = cfg
        .quota
        .providers
        .get(&snap.provider)
        .and_then(|p| p.show_windows.as_ref())
    else {
        return;
    };
    for w in &mut snap.windows {
        w.display = wanted.iter().any(|name| name == &w.name);
    }
}

/// A fresh read plus the interval its staleness is judged against.
pub struct Fetched {
    pub snap: QuotaSnapshot,
    pub interval_secs: u64,
}

/// What one successful read found, before it is merged with what was known.
#[derive(Debug)]
struct Reading {
    windows: Vec<WindowStat>,
    plan: Option<String>,
    exhausted: bool,
    warnings: Vec<String>,
    /// Where the key came from; never the key itself.
    credential: Option<String>,
}

impl Reading {
    fn apply_to(self, snap: &mut QuotaSnapshot, now: i64) {
        snap.windows = self.windows;
        snap.plan = self.plan;
        snap.exhausted = self.exhausted;
        snap.warnings = self.warnings;
        snap.credential = self.credential;
        snap.fetched_at_ms = Some(now);
    }
}

fn fetch_spec(spec: &Spec, use_server: bool) -> std::result::Result<Reading, String> {
    let found = credential::resolve(spec, use_server).map_err(|e| e.to_string())?;
    let request = request_for(spec, found.key.expose())?;
    let response = crate::http::send(&request).map_err(|e| e.to_string())?;
    interpret(spec, response.status, &response.body).map(|reading| Reading {
        credential: Some(found.origin),
        ..reading
    })
}

/// The request a spec describes, with the key in its header.
/// The HTTP request a spec would send, with `{key}` substituted. Public
/// for `quota doctor`, which re-uses the spec's own request building.
pub fn request_for(spec: &Spec, key: &str) -> std::result::Result<crate::http::Request, String> {
    let mut headers: Vec<(String, String)> = spec
        .request
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(auth) = &spec.auth {
        headers.push((auth.header.clone(), auth.format.replace("{key}", key)));
    }
    Ok(crate::http::Request {
        method: spec.request.method.clone(),
        url: spec.request.url.clone(),
        headers,
        body: None,
        timeout: Duration::from_secs(spec.request.timeout_secs),
    })
}

/// What a response means under a spec; the message of a `Failed` reading
/// is what the snapshot reports as its error.
fn interpret(spec: &Spec, http_status: u16, body: &str) -> std::result::Result<Reading, String> {
    let parsed: Parsed = spec
        .interpret(http_status, body)
        .map_err(|failed| failed.message)?;
    Ok(Reading {
        windows: parsed.windows,
        plan: parsed.plan,
        exhausted: parsed.exhausted,
        warnings: parsed.warnings,
        credential: None,
    })
}

/// A command plugin prints one `QuotaSnapshot` as JSON on stdout. A snapshot
/// without windows but with an `error` is a failed read, like any other.
fn run_plugin(plugin: &CommandSource) -> std::result::Result<Reading, String> {
    let stdout = run_command(&plugin.command, Duration::from_secs(20))?;
    let mut snap: QuotaSnapshot = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("{} printed no snapshot: {e}", plugin.command[0]))?;
    if snap.schema != SCHEMA {
        return Err(format!(
            "{} printed schema {}; this mdrv-oc reads schema {}",
            plugin.command[0], snap.schema, SCHEMA
        ));
    }
    if snap.windows.is_empty()
        && let Some(error) = snap.error
    {
        return Err(error);
    }
    let mut warnings = std::mem::take(&mut snap.warnings);
    warnings.extend(snap.error.clone());
    Ok(Reading {
        windows: snap.windows,
        plan: snap.plan,
        exhausted: snap.exhausted,
        warnings,
        credential: snap.credential,
    })
}

/// Run `argv`, capture stdout, give up after `timeout`. Stderr's first line
/// rides along in the error.
fn run_command(argv: &[String], timeout: Duration) -> std::result::Result<String, String> {
    let program = argv.first().ok_or("empty command")?;
    let mut child = Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let reader = std::thread::spawn(move || read_all(stdout));
    let err_reader = std::thread::spawn(move || read_all(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} did not finish within {}s",
                        timeout.as_secs_f64()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program}: {e}"));
            }
        }
    };
    let stdout = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let reason = stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("no output on stderr");
        // `ExitStatus`'s Display names the platform ("exit status" on unix,
        // "exit code" on windows) — say "exit code" everywhere so the
        // message (and its tests) do not move between CI jobs.
        return Err(format!(
            "{program} exit code: {}: {reason}",
            status.code().unwrap_or(-1)
        ));
    }
    String::from_utf8(stdout).map_err(|_| format!("{program} printed non-UTF-8 output"))
}

fn read_all<R: Read>(mut reader: R) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}

/// Refresh only the sources whose stored reading is older than their
/// interval — or that errored more than one interval ago — then return the
/// stored snapshot of *every* source (never-refreshed ones as empty
/// `Unknown` snapshots). The guard calls this each tick so an erroring
/// source retries at its own cadence instead of hammering every 20 s.
pub fn refresh_stale(
    sources: &[Source],
    cfg: &Config,
    use_server: bool,
) -> Result<Vec<QuotaSnapshot>> {
    let store = Store::load()?;
    let now = now_ms();
    let due: Vec<Source> = sources
        .iter()
        .filter(|s| {
            let interval = cfg.quota.interval_secs(s.id()).max(1) as i64 * 1000;
            let snap = store.providers.get(s.id());
            let last = snap
                .and_then(|q| q.fetched_at_ms)
                .unwrap_or(0)
                .max(snap.and_then(|q| q.error_at_ms).unwrap_or(0));
            now - last >= interval
        })
        .cloned()
        .collect();
    refresh(&due, cfg, use_server)?;
    stored(sources)
}

/// Every source's stored reading, as the last refresh left it — no request.
/// A source never read comes back as an empty `Unknown` snapshot.
pub fn stored(sources: &[Source]) -> Result<Vec<QuotaSnapshot>> {
    let store = Store::load()?;
    Ok(sources
        .iter()
        .map(|s| {
            store
                .providers
                .get(s.id())
                .cloned()
                .unwrap_or_else(|| QuotaSnapshot::empty(s.id(), s.label()))
        })
        .collect())
}

/// `stored`, with staleness and level judged against the clock now rather
/// than the moment of the last refresh — for a screen read while the daemon
/// may be down or behind. Still no request.
pub fn stored_now(sources: &[Source], cfg: &Config) -> Result<Vec<QuotaSnapshot>> {
    let now = now_ms();
    Ok(stored(sources)?
        .into_iter()
        .map(|mut snap| {
            let base = sources
                .iter()
                .find(|s| s.id() == snap.provider)
                .and_then(|s| s.interval_secs());
            let interval = cfg.quota.interval_secs_or(&snap.provider, base);
            if snap.error.is_none() {
                snap.classify(&cfg.quota.thresholds(&snap.provider), interval, now);
            }
            snap
        })
        .collect())
}

/// Read every source, then merge into the store under its lock. Returns
/// the snapshots as stored (so a failed read still carries the last good
/// numbers).
pub fn refresh(sources: &[Source], cfg: &Config, use_server: bool) -> Result<Vec<QuotaSnapshot>> {
    let fetched: Vec<Fetched> = sources.iter().map(|s| fetch(s, cfg, use_server)).collect();
    let now = now_ms();
    Store::with_locked(|store| {
        let mut out = Vec::with_capacity(fetched.len());
        for Fetched {
            snap,
            interval_secs,
        } in fetched
        {
            store.merge(&snap, interval_secs, now);
            let mut merged = store.providers.get(&snap.provider).cloned().unwrap_or(snap);
            // The merge computed the burn rate; time-based thresholds
            // need it, so a good reading is classified once more.
            if merged.error.is_none() {
                merged.classify(&cfg.quota.thresholds(&merged.provider), interval_secs, now);
            }
            out.push(merged);
        }
        Ok(out)
    })
}

/// Render every snapshot with `template`; one badge per line.
pub fn lines(snapshots: &[QuotaSnapshot], template: &str, colour: bool) -> Vec<String> {
    let now = now_ms();
    snapshots
        .iter()
        .map(|snap| format::render(template, snap, now, colour))
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn sources() -> Vec<Source> {
        vec![
            Source::Spec(Box::new(
                Spec::parse(
                    "id = \"alpha\"\nlabel = \"Alpha\"\naliases = [\"a\"]\n[request]\nurl = \"https://x.test\"\n[[windows]]\nname = \"w\"\nused_pct = \"p\"\n",
                    "alpha",
                )
                .unwrap(),
            )),
            Source::Spec(Box::new(
                Spec::parse(
                    "id = \"alphabet\"\nlabel = \"Alphabet\"\n[request]\nurl = \"https://x.test\"\n[[windows]]\nname = \"w\"\nused_pct = \"p\"\n",
                    "alphabet",
                )
                .unwrap(),
            )),
            Source::Command(CommandSource {
                id: "kiro".into(),
                label: "Kiro".into(),
                command: vec!["true".into()],
                interval_secs: None,
            }),
        ]
    }

    #[test]
    fn select_by_id_alias_prefix_or_everything() {
        let sources = sources();
        let ids = |wanted: &[&str]| -> Vec<String> {
            select(
                &sources,
                &wanted.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .unwrap()
            .into_iter()
            .map(|s| s.id().to_owned())
            .collect()
        };
        assert_eq!(ids(&[]), ["alpha", "alphabet", "kiro"]);
        assert_eq!(ids(&["a", "kiro"]), ["alpha", "kiro"]);
        assert_eq!(ids(&["alphabet"]), ["alphabet"]);
        let err = select(&sources, &["alph".to_owned()]).unwrap_err();
        assert!(matches!(err, Error::Ambiguous { .. }), "{err}");
        assert!(err.to_string().contains("alpha\n  • alphabet"), "{err}");
        let err = select(&sources, &["zzz".to_owned()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("zzz (known: alpha, alphabet, kiro)"),
            "{err}"
        );
    }

    #[test]
    fn load_lists_builtins_and_config_commands_and_honours_disabled() {
        let mut cfg = Config::parse("", Path::new("/nowhere/mdrv-oc/config.toml")).unwrap();
        cfg.quota.commands.insert(
            "kiro".into(),
            crate::config::CommandPlugin {
                label: Some("Kiro".into()),
                command: vec!["bun".into(), "run".into(), "kiro.ts".into()],
                interval_secs: Some(120),
            },
        );
        cfg.quota.providers.insert(
            "openkodo".into(),
            crate::config::ProviderSettings {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let loaded = load(&cfg, Path::new("/nowhere/mdrv-oc/config.toml")).unwrap();
        let ids: Vec<&str> = loaded.iter().map(Source::id).collect();
        assert_eq!(ids, ["kiro", "routerplus", "zai-coding-plan", "zaleris"]);
        assert_eq!(loaded[0].label(), "Kiro");
        assert_eq!(loaded[0].interval_secs(), Some(120));
        assert_eq!(loaded[1].interval_secs(), Some(60));
        assert_eq!(loaded[2].interval_secs(), Some(300));
    }

    #[test]
    fn a_spec_fetch_reports_a_missing_credential() {
        let source = &sources()[0];
        let cfg = Config::parse("", Path::new("/nowhere/mdrv-oc/config.toml")).unwrap();
        let fetched = fetch(source, &cfg, false);
        assert_eq!(fetched.snap.level, super::super::snapshot::Level::Unknown);
        assert!(fetched.snap.windows.is_empty());
        let err = fetched.snap.error.clone().unwrap();
        assert!(
            err.starts_with("no credential for provider alpha")
                && err.contains("no credential for provider alpha"),
            "{err}"
        );
        assert_eq!(fetched.interval_secs, 60);
    }

    /// Drives a real `sh` — unix only; Windows runners have no `sh` on PATH.
    #[cfg(unix)]
    #[test]
    fn show_windows_decides_what_the_badge_shares() {
        use crate::quota::snapshot::Level;
        let mk = || Reading {
            windows: vec![
                WindowStat {
                    name: "5h".into(),
                    used_pct: 10.0,
                    used: None,
                    limit: None,
                    remaining: None,
                    unit: None,
                    resets_at_ms: None,
                    primary: true,
                    level: Level::Ok,
                    display: false,
                },
                WindowStat {
                    name: "7d".into(),
                    used_pct: 20.0,
                    used: None,
                    limit: None,
                    remaining: None,
                    unit: None,
                    resets_at_ms: None,
                    primary: false,
                    level: Level::Ok,
                    // As the builtin spec declares it.
                    display: true,
                },
            ],
            plan: None,
            exhausted: false,
            warnings: Vec::new(),
            credential: None,
        };
        let path = std::path::Path::new("/nowhere/config.toml");
        let cfg = crate::config::Config::parse(
            "[quota.providers.openkodo]\nshow_windows = [\"7d\"]\n",
            path,
        )
        .unwrap();
        let snap = finish("openkodo", "Kodo", Ok(mk()), &cfg, None).snap;
        // The list is the whole truth: what it omits is hidden, even the
        // primary.
        assert!(!snap.windows[0].display);
        assert!(snap.windows[1].display);

        // No override: what the spec declared stands.
        let cfg = crate::config::Config::parse("[quota]\n", path).unwrap();
        let snap = finish("openkodo", "Kodo", Ok(mk()), &cfg, None).snap;
        assert!(!snap.windows[0].display);
        assert!(snap.windows[1].display);
    }

    #[test]
    fn a_plugin_snapshot_is_normalised() {
        let plugin = CommandSource {
            id: "kiro".into(),
            label: "Kiro".into(),
            command: vec![
                "sh".into(),
                "-c".into(),
                r##"echo '{"schema":1,"provider":"","label":"","level":"ok","windows":[{"name":"w","used_pct":10}],"fetched_at_ms":5}'"##
                    .into(),
            ],
            interval_secs: None,
        };
        let outcome = run_plugin(&plugin).unwrap();
        assert_eq!(outcome.windows[0].name, "w");
        assert_eq!(outcome.windows[0].used_pct, 10.0);
        assert_eq!(outcome.credential, None);
        // Windows plus an error: the error rides along as a warning.
        let partial = CommandSource {
            command: vec![
                "sh".into(),
                "-c".into(),
                r#"echo '{"schema":1,"windows":[{"name":"w","used_pct":10}],"error":"HTTP 429: slow down"}'"#
                    .into(),
            ],
            ..plugin.clone()
        };
        assert_eq!(
            run_plugin(&partial).unwrap().warnings,
            ["HTTP 429: slow down"]
        );
        // No windows and an error: a failed read, like any other.
        let failing = CommandSource {
            command: vec![
                "sh".into(),
                "-c".into(),
                r#"echo '{"schema":1,"error":"HTTP 401: nope"}'"#.into(),
            ],
            ..plugin.clone()
        };
        assert_eq!(run_plugin(&failing).unwrap_err(), "HTTP 401: nope");
        let bad = CommandSource {
            command: vec!["sh".into(), "-c".into(), r#"echo '{"schema":2}'"#.into()],
            ..plugin.clone()
        };
        assert_eq!(
            run_plugin(&bad).unwrap_err(),
            "sh printed schema 2; this mdrv-oc reads schema 1"
        );
        let loud = CommandSource {
            command: vec!["sh".into(), "-c".into(), "echo nope >&2; exit 4".into()],
            ..plugin.clone()
        };
        assert_eq!(run_plugin(&loud).unwrap_err(), "sh exit code: 4: nope");
        let slow = CommandSource {
            command: vec!["sh".into(), "-c".into(), "sleep 5".into()],
            ..plugin.clone()
        };
        let start = Instant::now();
        assert_eq!(
            run_command(&slow.command, Duration::from_millis(300)).unwrap_err(),
            "sh did not finish within 0.3s"
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    /// The spawn-failure path works everywhere, no `sh` needed.
    #[test]
    fn a_plugin_with_a_missing_program_fails_cleanly() {
        let plugin = CommandSource {
            id: "ghost".into(),
            label: "Ghost".into(),
            command: vec!["mdrv-oc-no-such-program".into()],
            interval_secs: None,
        };
        let err = run_plugin(&plugin).unwrap_err();
        assert!(
            err.contains("mdrv-oc-no-such-program"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn a_spec_fetch_over_http_builds_a_snapshot() {
        let server = crate::testutil::MockServer::spawn(
            "200",
            r#"{"p": 42, "plan": "Ultra", "when": "2026-12-31T00:00:00Z"}"#,
            &[],
        );
        let spec = Spec::parse(
            &format!(
                "id = \"mock\"\nlabel = \"Mock\"\nplan = \"plan\"\n[request]\nurl = \"{}\"\n[[credentials]]\nenv = \"MDRV_OC_TEST_KEY_HTTP\"\n[auth]\nheader = \"X-Key\"\nformat = \"{{key}}\"\n[[windows]]\nname = \"daily\"\nused_pct = \"p\"\nresets_at = {{ path = \"when\", unit = \"iso8601\" }}\nprimary = true\n",
                server.url("/balance")
            ),
            "mock",
        )
        .unwrap();
        unsafe { std::env::set_var("MDRV_OC_TEST_KEY_HTTP", "test-key") };
        let outcome = fetch_spec(&spec, false);
        unsafe { std::env::remove_var("MDRV_OC_TEST_KEY_HTTP") };
        let outcome = outcome.unwrap();
        assert_eq!(outcome.windows[0].used_pct, 42.0);
        assert_eq!(outcome.windows[0].resets_at_ms, Some(1_798_675_200_000));
        assert_eq!(outcome.plan.as_deref(), Some("Ultra"));
        assert!(!outcome.exhausted);
        assert!(outcome.warnings.is_empty());
        assert_eq!(
            outcome.credential.as_deref(),
            Some("env:MDRV_OC_TEST_KEY_HTTP")
        );
        let requests = server.requests();
        assert!(requests[0].contains("x-key: test-key"), "{requests:?}");
        assert!(
            requests[0].contains(&format!("user-agent: mdrv-oc/{}", crate::VERSION)),
            "{requests:?}"
        );
    }

    #[test]
    fn refresh_stores_through_the_state_dir() {
        let dir =
            std::env::temp_dir().join(format!("mdrv-oc-quota-refresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::parse("", Path::new("/nowhere/mdrv-oc/config.toml")).unwrap();
        let server = crate::testutil::MockServer::spawn("200", r#"{"p": 42}"#, &[]);
        let spec = Spec::parse(
            &format!(
                "id = \"mock\"\nlabel = \"Mock\"\n[request]\nurl = \"{}\"\n[[credentials]]\nenv = \"MDRV_OC_TEST_KEY_REFRESH\"\n[[windows]]\nname = \"daily\"\nused_pct = \"p\"\nprimary = true\n",
                server.url("/balance")
            ),
            "mock",
        )
        .unwrap();
        // Test-only variables; this is the only test touching the state dir.
        unsafe {
            std::env::set_var("MDRV_OC_STATE_DIR", &dir);
            std::env::set_var("MDRV_OC_TEST_KEY_REFRESH", "test-key");
        }
        let out = refresh(&[Source::Spec(Box::new(spec))], &cfg, false).unwrap();
        unsafe {
            std::env::remove_var("MDRV_OC_STATE_DIR");
            std::env::remove_var("MDRV_OC_TEST_KEY_REFRESH");
        }
        assert_eq!(out[0].pct(), Some(42.0));
        assert_eq!(out[0].level, super::super::snapshot::Level::Ok);
        assert!(dir.join("quota.json").is_file(), "{dir:?}");
        assert!(dir.join("quota.lock").is_file(), "{dir:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
