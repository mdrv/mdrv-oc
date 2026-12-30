// ===========================================================================
// quota/snapshot.rs — the contract every quota consumer reads.
//
// `QuotaSnapshot` is what `mdrv-oc quota status --json` prints (a `Store` of
// them), what a command plugin prints, and what a Herdr segment, the oc-quota
// toast or any other tool may rely on. `schema` starts at 1; fields are only
// ever added, never renamed or removed.
//
// The store is one JSON file beside the schedule queue, written atomically
// under a lock so a daemon tick and a manual `quota check` never interleave.
// A failed fetch never erases the last good numbers: it records the error
// and lets the numbers age into `stale`.
// ===========================================================================

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Thresholds;
use crate::error::{Error, Result};

pub const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Stop,
    #[default]
    Unknown,
}

impl Level {
    /// The level of a share already used.
    pub fn of(used_pct: f64, thresholds: &Thresholds) -> Level {
        if used_pct >= thresholds.stop_pct {
            Level::Stop
        } else if used_pct >= thresholds.warn_pct {
            Level::Warn
        } else {
            Level::Ok
        }
    }

    /// Process exit code of `quota check` / `quota status`: 0 ok, 3 warn,
    /// 4 stop, 5 unknown. Distinct from 1 (error) and 2 (usage).
    pub fn exit_code(self) -> i32 {
        match self {
            Level::Ok => 0,
            Level::Warn => 3,
            Level::Stop => 4,
            Level::Unknown => 5,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Stop => "stop",
            Level::Unknown => "unknown",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowStat {
    pub name: String,
    /// Share of the window already used, 0–100.
    pub used_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    /// The window `{pct}` and the guard act on.
    #[serde(default)]
    pub primary: bool,
    /// This window on its own, against the thresholds; set by
    /// [`QuotaSnapshot::classify`].
    #[serde(default)]
    pub level: Level,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub schema: u32,
    /// Provider id (the source's `id`). A command plugin may leave it out:
    /// its `[quota.commands.<id>]` entry already names it.
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Recomputed from the windows and the thresholds after every read, so
    /// a plugin need not print it.
    #[serde(default)]
    pub level: Level,
    #[serde(default)]
    pub windows: Vec<WindowStat>,
    /// Time of the last successful read (epoch ms); kept across failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<i64>,
    /// The numbers are older than twice the refresh interval: a hint, not
    /// a measurement.
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_at_ms: Option<i64>,
    /// Windows that were skipped, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Where the key came from (`opencode credential store`, `env:NAME`,
    /// `command:pass show …`) — never the key itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// The provider itself said the quota is gone (regardless of numbers).
    #[serde(default)]
    pub exhausted: bool,
}

impl QuotaSnapshot {
    /// An empty, level-`unknown` snapshot for a provider.
    pub fn empty(provider: &str, label: &str) -> QuotaSnapshot {
        QuotaSnapshot {
            schema: SCHEMA,
            provider: provider.to_owned(),
            label: label.to_owned(),
            plan: None,
            level: Level::Unknown,
            windows: Vec::new(),
            fetched_at_ms: None,
            stale: true,
            error: None,
            error_at_ms: None,
            warnings: Vec::new(),
            credential: None,
            exhausted: false,
        }
    }

    /// The window the badge speaks for: the primary one, else the fullest.
    pub fn primary(&self) -> Option<&WindowStat> {
        self.windows.iter().find(|w| w.primary).or_else(|| {
            self.windows
                .iter()
                .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
        })
    }

    /// The share the one-line badge shows: the primary window's, else the
    /// largest of all windows.
    pub fn pct(&self) -> Option<f64> {
        self.primary().map(|w| w.used_pct)
    }

    /// Set `level` and `stale` from the thresholds and the age of the data.
    pub fn classify(&mut self, thresholds: &Thresholds, interval_secs: u64, now: i64) {
        for w in &mut self.windows {
            w.level = if self.exhausted {
                Level::Stop
            } else {
                Level::of(w.used_pct, thresholds)
            };
        }
        self.level = self.primary().map_or(Level::Unknown, |w| w.level);
        self.stale = self.is_stale(interval_secs, now);
    }

    pub fn is_stale(&self, interval_secs: u64, now: i64) -> bool {
        match self.fetched_at_ms {
            None => true,
            Some(at) => now.saturating_sub(at) >= 2 * (interval_secs as i64) * 1000,
        }
    }

    /// Record a failed read, keeping the last good numbers.
    pub fn mark_failed(&mut self, error: String, now: i64, interval_secs: u64) {
        self.error = Some(error);
        self.error_at_ms = Some(now);
        self.level = Level::Unknown;
        // The windows keep their numbers (the last good read) but no longer
        // claim a level: nothing says they still hold.
        for window in &mut self.windows {
            window.level = Level::Unknown;
        }
        self.warnings.clear();
        self.stale = self.is_stale(interval_secs, now);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    pub schema: u32,
    #[serde(default)]
    pub providers: BTreeMap<String, QuotaSnapshot>,
}

impl Store {
    /// `<state>/mdrv-oc/quota.json`.
    pub fn path() -> Result<PathBuf> {
        Ok(state_dir()?.join("quota.json"))
    }

    pub fn load() -> Result<Store> {
        Self::load_from(&Self::path()?)
    }

    pub fn load_from(path: &Path) -> Result<Store> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            // No file yet — an empty store, not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::empty()),
            Err(e) => return Err(e.into()),
        };
        let mut store: Store = serde_json::from_slice(&bytes).map_err(|e| Error::InvalidInput {
            msg: format!("{} is corrupt: {e}", path.display()),
        })?;
        store.schema = SCHEMA;
        Ok(store)
    }

    pub fn empty() -> Store {
        Store {
            schema: SCHEMA,
            providers: BTreeMap::new(),
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path()?)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        {
            let f = std::fs::File::create(&tmp)?;
            let mut w = std::io::BufWriter::new(f);
            serde_json::to_writer_pretty(&mut w, self).map_err(|e| Error::InvalidInput {
                msg: format!("serializing the quota store failed: {e}"),
            })?;
            w.write_all(b"\n")?;
            w.flush()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Fold one read into the store. A failed read keeps the previous
    /// numbers; a good read replaces them.
    pub fn merge(&mut self, snap: &QuotaSnapshot, interval_secs: u64, now: i64) {
        let prev = self.providers.get_mut(&snap.provider);
        if let Some(error) = &snap.error
            && let Some(prev) = prev.filter(|p| p.fetched_at_ms.is_some())
        {
            prev.label = snap.label.clone();
            prev.credential = snap.credential.clone();
            prev.mark_failed(error.clone(), now, interval_secs);
            return;
        }
        self.providers.insert(snap.provider.clone(), snap.clone());
    }

    /// Run `f` with the store loaded and locked, saving what it leaves. The
    /// daemon tick and the CLI both go through this.
    pub fn with_locked<T>(f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        Self::with_locked_at(&Self::path()?, f)
    }

    /// [`Self::with_locked`] for an explicit store path; the lock file sits
    /// beside it (`quota.lock`).
    pub fn with_locked_at<T>(path: &Path, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        let lock_path = path.with_extension("lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&lock_path)?;
        // std file locking (Rust ≥1.89): a blocking exclusive lock serializes
        // daemon and CLI writes of the store.
        file.lock().map_err(|e| Error::InvalidInput {
            msg: format!("could not lock the quota store: {e}"),
        })?;
        let out = (|| {
            let mut store = Store::load_from(path)?;
            let out = f(&mut store)?;
            store.save_to(path)?;
            Ok(out)
        })();
        let _ = file.unlock();
        out
    }
}

/// `<state>/mdrv-oc` (`$MDRV_OC_STATE_DIR`, else `$XDG_STATE_HOME` when
/// absolute, else `$HOME/.local/state`), the same base OpenCode itself uses
/// for its service registration.
pub fn state_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("MDRV_OC_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            crate::pathutil::home_dir()
                .map(PathBuf::from)
                .map(|h| h.join(".local/state"))
        })
        .ok_or(Error::DbNotFound {
            detail: "neither $XDG_STATE_HOME nor $HOME/$USERPROFILE is set".into(),
        })?;
    Ok(base.join("mdrv-oc"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn thresholds() -> Thresholds {
        Thresholds {
            warn_pct: 97.0,
            stop_pct: 99.0,
        }
    }

    fn window(name: &str, pct: f64, primary: bool) -> WindowStat {
        WindowStat {
            name: name.into(),
            used_pct: pct,
            used: None,
            limit: None,
            unit: None,
            resets_at_ms: Some(1_798_675_200_000),
            primary,
            level: Level::Unknown,
        }
    }

    #[test]
    fn levels_follow_the_thresholds() {
        let t = thresholds();
        assert_eq!(Level::of(0.0, &t), Level::Ok);
        assert_eq!(Level::of(96.9, &t), Level::Ok);
        assert_eq!(Level::of(97.0, &t), Level::Warn);
        assert_eq!(Level::of(98.9, &t), Level::Warn);
        assert_eq!(Level::of(99.0, &t), Level::Stop);
        assert_eq!(Level::of(100.0, &t), Level::Stop);
        assert_eq!(
            [Level::Ok, Level::Warn, Level::Stop, Level::Unknown].map(Level::exit_code),
            [0, 3, 4, 5]
        );
        assert_eq!(Level::Warn.to_string(), "warn");
    }

    #[test]
    fn pct_prefers_the_primary_window_else_the_fullest() {
        let mut snap = QuotaSnapshot::empty("x", "X");
        assert_eq!(snap.pct(), None);
        assert_eq!(snap.level, Level::Unknown);
        snap.windows = vec![window("7d", 40.0, false), window("5h", 10.0, false)];
        assert_eq!(snap.pct(), Some(40.0));
        snap.windows = vec![window("5h", 10.0, true), window("7d", 99.5, false)];
        assert_eq!(snap.pct(), Some(10.0));
        snap.classify(&thresholds(), 60, 1_000_000);
        assert_eq!(snap.level, Level::Ok);
        snap.exhausted = true;
        snap.classify(&thresholds(), 60, 1_000_000);
        assert_eq!(snap.level, Level::Stop);
    }

    #[test]
    fn stale_after_twice_the_interval() {
        let mut snap = QuotaSnapshot::empty("x", "X");
        snap.windows = vec![window("5h", 98.0, true)];
        let now = 10_000_000;
        snap.classify(&thresholds(), 60, now);
        assert!(snap.stale, "no successful read yet");
        snap.fetched_at_ms = Some(now - 119_999);
        snap.classify(&thresholds(), 60, now);
        assert_eq!((snap.stale, snap.level), (false, Level::Warn));
        snap.fetched_at_ms = Some(now - 120_000);
        snap.classify(&thresholds(), 60, now);
        assert!(snap.stale);
    }

    #[test]
    fn a_failed_read_keeps_the_last_good_numbers() {
        let mut store = Store::empty();
        let now = 5_000_000;
        let mut good = QuotaSnapshot::empty("zai", "GLM");
        good.windows = vec![window("5h", 42.0, true)];
        good.fetched_at_ms = Some(now);
        good.credential = Some("opencode credential store".into());
        good.classify(&thresholds(), 60, now);
        store.merge(&good, 60, now);

        let mut bad = QuotaSnapshot::empty("zai", "GLM");
        bad.error = Some("HTTP 429: slow down".into());
        bad.credential = Some("env:ZHIPU_API_KEY".into());
        store.merge(&bad, 60, now + 30_000);

        let kept = &store.providers["zai"];
        assert_eq!(kept.windows, vec![window("5h", 42.0, true)]);
        assert_eq!(kept.fetched_at_ms, Some(now));
        assert_eq!(kept.level, Level::Unknown);
        assert_eq!(kept.error.as_deref(), Some("HTTP 429: slow down"));
        assert_eq!(kept.error_at_ms, Some(now + 30_000));
        assert_eq!(kept.credential.as_deref(), Some("env:ZHIPU_API_KEY"));
        assert!(!kept.stale, "30 s old data is still fresh");

        // A failure for a provider never read is stored as unknown.
        let mut fresh = QuotaSnapshot::empty("kiro", "Kiro");
        fresh.error = Some("no key".into());
        store.merge(&fresh, 60, now);
        assert_eq!(store.providers["kiro"].level, Level::Unknown);
        assert_eq!(store.providers["kiro"].error.as_deref(), Some("no key"));

        // A good read replaces the numbers and clears the error.
        let mut again = QuotaSnapshot::empty("zai", "GLM");
        again.windows = vec![window("5h", 50.0, true)];
        again.fetched_at_ms = Some(now + 60_000);
        again.classify(&thresholds(), 60, now + 60_000);
        store.merge(&again, 60, now + 60_000);
        assert_eq!(store.providers["zai"].level, Level::Ok);
        assert_eq!(store.providers["zai"].error, None);
    }

    #[test]
    fn store_round_trips_through_a_file() {
        let dir = std::env::temp_dir().join(format!("mdrv-oc-quota-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quota.json");
        assert_eq!(Store::load_from(&path).unwrap(), Store::empty());

        let mut store = Store::empty();
        let mut snap = QuotaSnapshot::empty("zaleris", "Zaleris");
        snap.plan = Some("Ultra".into());
        snap.windows = vec![WindowStat {
            name: "daily".into(),
            used_pct: 21.43,
            used: Some(1500.0),
            limit: Some(6000.0),
            unit: Some("coins".into()),
            resets_at_ms: Some(1_798_675_200_000),
            primary: true,
            level: Level::Unknown,
        }];
        snap.fetched_at_ms = Some(1_798_600_000_000);
        snap.classify(&thresholds(), 300, 1_798_600_000_000);
        store.merge(&snap, 300, 1_798_600_000_000);
        store.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\n  \"schema\": 1,"), "{text}");
        assert!(text.ends_with("}\n"), "{text}");
        assert_eq!(Store::load_from(&path).unwrap(), store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_locked_sees_earlier_writes() {
        let dir = std::env::temp_dir().join(format!("mdrv-oc-quota-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("quota.json");
        let written = Store::with_locked_at(&path, |store| {
            store
                .providers
                .insert("a".into(), QuotaSnapshot::empty("a", "A"));
            Ok(7)
        })
        .unwrap();
        assert_eq!(written, 7);
        let read = Store::with_locked_at(&path, |store| Ok(store.providers.len())).unwrap();
        assert_eq!(read, 1);
        assert!(dir.join("nested").join("quota.lock").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
