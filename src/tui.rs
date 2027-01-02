// ---------------------------------------------------------------------------
// tui.rs — the embedded Nushell console behind `mdrv-oc tui`.
//
// The console is a plain Nushell script (nu/console.nu; it needs Nushell
// 0.118+ for the `tui` command family) compiled into the binary with
// include_str!, so an installed binary always carries its matching console.
// `run` hands the script to the user's nushell; `extract` writes it out for
// customizing. A customized copy at <config>/mdrv-oc/console.nu (or the path
// in $MDRV_OC_CONSOLE) replaces the embedded one, so tweaks survive binary
// updates.
//
// Running scripts always set $MDRV_OC_BIN to their own executable before the
// console spawns, so the console's actions hit the very binary that opened
// it — a `nu console.nu` without that variable falls back to PATH.
// ---------------------------------------------------------------------------

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result};

/// The console script itself, byte for byte the repo's `nu/console.nu`.
pub const CONSOLE_SCRIPT: &str = include_str!("../nu/console.nu");

/// The script source for a run: a customized copy or the embedded one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A user-managed script — run it as-is, never overwrite it.
    Custom(PathBuf),
    /// The script compiled into this binary — written into the cache dir.
    Embedded,
}

/// Cache directory for the embedded script's runnable copy:
/// `$MDRV_OC_CACHE_DIR` > `$XDG_CACHE_HOME` > `~/.cache`, plus `mdrv-oc`.
pub fn cache_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("MDRV_OC_CACHE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            crate::pathutil::home_dir()
                .map(PathBuf::from)
                .map(|h| h.join(".cache"))
        })
        .ok_or(Error::DbNotFound {
            detail: "neither $XDG_CACHE_HOME nor $HOME/$USERPROFILE is set".into(),
        })?;
    Ok(base.join("mdrv-oc"))
}

/// Where the embedded copy is written so `tui debug`-style one-liners can
/// `use` it without a checkout.
pub fn embedded_copy_path() -> Result<PathBuf> {
    Ok(cache_dir()?.join("console.nu"))
}

/// Where a customized console is looked up when `$MDRV_OC_CONSOLE` is unset.
pub fn config_console_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| PathBuf::from(s).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            crate::pathutil::home_dir()
                .map(PathBuf::from)
                .map(|h| h.join(".config"))
        })
        .ok_or(Error::DbNotFound {
            detail: "neither $XDG_CONFIG_HOME nor $HOME/$USERPROFILE is set".into(),
        })?;
    Ok(base.join("mdrv-oc/console.nu"))
}

/// Which script a run (or extraction hint) should use: an explicit path,
/// `$MDRV_OC_CONSOLE`, an existing `<config>/mdrv-oc/console.nu`, else the
/// embedded script.
pub fn resolve(explicit: Option<&Path>) -> Result<Source> {
    if let Some(path) = explicit {
        return Ok(Source::Custom(crate::pathutil::expand_home(
            &path.to_string_lossy(),
        )));
    }
    if let Some(path) = std::env::var_os("MDRV_OC_CONSOLE") {
        return Ok(Source::Custom(crate::pathutil::expand_home(
            &path.to_string_lossy(),
        )));
    }
    let candidate = config_console_path()?;
    if candidate.is_file() {
        return Ok(Source::Custom(candidate));
    }
    Ok(Source::Embedded)
}

/// Write the embedded script to `path` so it can be customized. Refuses to
/// clobber an existing file unless `force` — the file may hold hand edits.
pub fn write_script(path: &Path, force: bool) -> Result<()> {
    let path = crate::pathutil::expand_home(&path.to_string_lossy());
    if path.exists() && !force {
        return Err(Error::InvalidInput {
            msg: format!(
                "{} already exists — delete it or pass --force to overwrite it",
                path.display()
            ),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(Error::Io)?;
    }
    let tmp = path.with_extension("nu.tmp");
    std::fs::write(&tmp, CONSOLE_SCRIPT).map_err(Error::Io)?;
    std::fs::rename(&tmp, &path).map_err(Error::Io)?;
    Ok(())
}

/// The script path to hand to nushell: custom scripts run in place, the
/// embedded script is written into the cache dir first.
pub fn script_for_running(source: &Source) -> Result<PathBuf> {
    match source {
        Source::Custom(path) => Ok(path.clone()),
        Source::Embedded => {
            let path = embedded_copy_path()?;
            let tmp = path.with_extension("nu.tmp");
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(Error::Io)?;
            }
            std::fs::write(&tmp, CONSOLE_SCRIPT).map_err(Error::Io)?;
            std::fs::rename(&tmp, &path).map_err(Error::Io)?;
            Ok(path)
        }
    }
}

/// Run `script` with the user's nushell and return its exit code. Stdio is
/// inherited — this is a terminal app. `bin` is exported as `$env.MDRV_OC_BIN`
/// so console actions call this exact binary.
pub fn run(script: &Path, bin: &Path, debug: bool) -> Result<i32> {
    let nu = std::env::var_os("MDRV_OC_NU_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nu"));
    let mut cmd = Command::new(&nu);
    cmd.arg(script);
    if debug {
        // `nu script.nu --debug` reaches the script's `main [--debug]`.
        cmd.arg("--debug");
    }
    let status = cmd.env("MDRV_OC_BIN", bin).status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::External {
                cmd: format!("{} <script>", nu.display()),
                detail: "nushell was not found — install nu 0.118+ or set $MDRV_OC_NU_BIN".into(),
            }
        } else {
            Error::Io(e)
        }
    })?;
    Ok(status.code().unwrap_or(130))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn the_embedded_script_is_the_console() {
        assert_eq!(CONSOLE_SCRIPT.lines().next(), Some("#!/usr/bin/env nu"));
        assert!(CONSOLE_SCRIPT.contains("export def rows"));
        assert!(CONSOLE_SCRIPT.contains("def main [--debug]"));
    }

    #[test]
    fn cache_dir_follows_the_env_var() {
        let dir = std::env::temp_dir().join("mdrv-oc-tui-cache-test");
        // SAFETY: single-threaded test touching a fresh variable name.
        unsafe { std::env::set_var("MDRV_OC_CACHE_DIR", &dir) };
        let path = embedded_copy_path().unwrap();
        // SAFETY: see above.
        unsafe { std::env::remove_var("MDRV_OC_CACHE_DIR") };
        assert_eq!(path, dir.join("console.nu"));
    }

    #[test]
    fn resolve_prefers_explicit_then_env_then_config_then_embedded() {
        let root = std::env::temp_dir().join("mdrv-oc-tui-resolve-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config/mdrv-oc")).unwrap();
        let custom = root.join("my-console.nu");
        std::fs::write(&custom, "def main [] {}").unwrap();

        // SAFETY: these tests own their environment variables; parallel
        // tests read them fresh on every call.
        unsafe {
            std::env::remove_var("MDRV_OC_CONSOLE");
            std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        }
        assert_eq!(resolve(None).unwrap(), Source::Embedded);

        unsafe { std::env::set_var("MDRV_OC_CONSOLE", &custom) };
        assert_eq!(resolve(None).unwrap(), Source::Custom(custom.clone()));

        unsafe { std::env::remove_var("MDRV_OC_CONSOLE") };
        assert_eq!(
            resolve(Some(root.join("other.nu").as_path())).unwrap(),
            Source::Custom(root.join("other.nu"))
        );

        std::fs::write(root.join("config/mdrv-oc/console.nu"), "def main [] {}").unwrap();
        assert_eq!(
            resolve(None).unwrap(),
            Source::Custom(root.join("config/mdrv-oc/console.nu"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_embedded_copy_creates_its_cache_parent() {
        let root = std::env::temp_dir().join("mdrv-oc-tui-script-for-running-test");
        let _ = std::fs::remove_dir_all(&root);
        // SAFETY: single-threaded test touching a fresh variable name.
        unsafe { std::env::set_var("MDRV_OC_CACHE_DIR", root.join("deep/nested")) };
        let path = script_for_running(&Source::Embedded).unwrap();
        // SAFETY: see above.
        unsafe { std::env::remove_var("MDRV_OC_CACHE_DIR") };
        assert_eq!(path, root.join("deep/nested/console.nu"));
        assert_eq!(std::fs::read(&path).unwrap(), CONSOLE_SCRIPT.as_bytes());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_script_refuses_to_clobber_and_force_wins() {
        let root = std::env::temp_dir().join("mdrv-oc-tui-write-test");
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested/console.nu");

        write_script(&path, false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), CONSOLE_SCRIPT.as_bytes());

        let err = write_script(&path, false).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        write_script(&path, true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), CONSOLE_SCRIPT.as_bytes());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn run_returns_the_child_exit_code() {
        let root = std::env::temp_dir().join("mdrv-oc-tui-run-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fake_nu = root.join("fake-nu");
        std::fs::write(&fake_nu, "#!/bin/sh\nexit 7\n").unwrap();
        crate::testutil::make_executable(&fake_nu);

        let script = root.join("console.nu");
        std::fs::write(&script, "def main [] {}").unwrap();

        // SAFETY: single-threaded test touching a fresh variable name.
        unsafe { std::env::set_var("MDRV_OC_NU_BIN", &fake_nu) };
        let code = run(&script, Path::new("/usr/bin/mdrv-oc"), false).unwrap();
        // SAFETY: see above.
        unsafe { std::env::remove_var("MDRV_OC_NU_BIN") };
        assert_eq!(code, 7);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_nushell_is_reported_with_the_fix() {
        let root = std::env::temp_dir().join("mdrv-oc-tui-nu-missing-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // SAFETY: single-threaded test touching a fresh variable name.
        unsafe { std::env::set_var("MDRV_OC_NU_BIN", root.join("no-such-nu")) };
        let err = run(Path::new("/dev/null"), Path::new("mdrv-oc"), false).unwrap_err();
        // SAFETY: see above.
        unsafe { std::env::remove_var("MDRV_OC_NU_BIN") };

        assert!(err.to_string().contains("MDRV_OC_NU_BIN"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
