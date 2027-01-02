// ---------------------------------------------------------------------------
// commands/config.rs — `mdrv-oc config`: the path of mdrv-oc's own TOML file
// and dotted-key get/set/unset on it, plus `apply`, which takes a whole
// document. Edits go through `config::set_value` / `config::apply_document`,
// which preserve comments and layout and re-validate the whole document
// before writing, so a typo can never corrupt the file.
// ---------------------------------------------------------------------------

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::json;

use mdrv_oc::config;

use super::Output;
use super::util::ask_yes;

/// What a brand-new file starts as: comments only, so it parses and every
/// key is still "not set".
const NEW_FILE: &str = concat!(
    "# mdrv-oc configuration (TOML). Everything here is optional.\n",
    "#   [quota]                interval_secs, warn_pct, stop_pct, warn_minutes, stop_minutes,\n",
    "#                          spec_dir, [quota.format], [quota.guard], [[quota.routes]]\n",
    "#   [quota.providers.<id>]  enabled, interval_secs, warn_pct, stop_pct, warn_minutes, stop_minutes\n",
    "#   [quota.commands.<id>]  command, label, interval_secs\n",
    "# `mdrv-oc config set KEY VALUE` edits this file without touching comments.\n",
    "# Docs: https://github.com/mdrv/mdrv-oc#quota-configuration\n",
);

/// `config defaults` — print the built-in defaults as JSON, so a UI can
/// show "what an unset key means" without copying the numbers anywhere
/// else. This is the binary's own truth, not a second copy of it.
pub(crate) fn cmd_config_defaults(out: Output) -> Result<()> {
    let defaults = serde_json::to_value(mdrv_oc::config::Config::default())?;
    out.emit(&defaults, || {
        println!(
            "{}",
            serde_json::to_string_pretty(&defaults)
                .unwrap_or_else(|_| "defaults could not be rendered".to_string())
        )
    });
    Ok(())
}

/// `config apply --file DRAFT` — replace the file with a whole document,
/// once it parses as a whole. `--base` names the untouched copy the draft
/// was taken from: when the live file has changed since, nothing is
/// written. `--dry-run` only checks. The previous file is kept as
/// `config.toml.bak`.
pub(crate) fn cmd_config_apply(
    draft: &Path,
    base: Option<&Path>,
    dry_run: bool,
    out: Output,
) -> Result<()> {
    let path = config::config_path()?;
    let backup = config::apply_document(&path, draft, base, dry_run)
        .with_context(|| format!("applying {}", draft.display()))?;
    out.emit(
        &json!({
            "path": &path,
            "draft": draft,
            "applied": !dry_run,
            "backup": &backup,
        }),
        || match (&backup, dry_run) {
            (Some(backup), false) => println!(
                "{}: applied (the previous file is kept as {})",
                path.display(),
                backup.display()
            ),
            (None, false) => println!("{}: applied", path.display()),
            (_, true) => println!(
                "{}: the draft parses (dry run — nothing written)",
                path.display()
            ),
        },
    );
    Ok(())
}

/// `config path` — where the config lives (the file may not exist yet).
pub(crate) fn cmd_config_path() -> Result<()> {
    println!("{}", config::config_path()?.display());
    Ok(())
}

/// `config get KEY` — one value by dotted key. Exit 1 when unset, so shell
/// snippets can fall back to a default.
pub(crate) fn cmd_config_get(key: &str, out: Output) -> Result<()> {
    let path = config::config_path()?;
    let value =
        config::get_value(&path, key)?.ok_or_else(|| anyhow::anyhow!("{key} is not set"))?;
    out.emit(&value, || print_value(&value));
    Ok(())
}

/// Human `config get`: a string prints bare, a table prints as JSON,
/// everything else prints as TOML would show it.
fn print_value(value: &serde_json::Value) {
    match value {
        serde_json::Value::String(text) => println!("{text}"),
        serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
            println!("{}", serde_json::to_string_pretty(value).unwrap());
        }
        other => println!("{other}"),
    }
}

/// `config set KEY VALUE` — VALUE is parsed as a TOML value, so numbers stay
/// numbers and `["bun", "run", "kiro.ts"]` becomes an array.
pub(crate) fn cmd_config_set(key: &str, value: &str) -> Result<()> {
    let path = config::config_path()?;
    config::set_value(&path, key, value)
        .with_context(|| format!("setting {key} in {}", path.display()))?;
    Ok(())
}

/// `config unset KEY` — no-op when the key is already absent.
pub(crate) fn cmd_config_unset(key: &str) -> Result<()> {
    let path = config::config_path()?;
    config::unset_value(&path, key)
        .with_context(|| format!("unsetting {key} in {}", path.display()))?;
    Ok(())
}

/// `config edit` — open the file in `$VISUAL`/`$EDITOR` (arguments allowed,
/// as in `code --wait`) and parse it on the way out. A file that does not
/// parse stays on disk — it is the user's — but the command says so, offers
/// to reopen it, and exits 1 when left broken.
pub(crate) fn cmd_config_edit(out: Output) -> Result<()> {
    let path = config::config_path()?;
    // The editor first: with none set there is nothing to do, and no file
    // should appear for an edit that never happens.
    let editor = std::env::var_os("VISUAL")
        .or_else(|| std::env::var_os("EDITOR"))
        .filter(|value| !value.is_empty())
        .context("neither $VISUAL nor $EDITOR is set")?;
    let editor = editor.to_string_lossy();
    let mut words = editor.split_whitespace();
    let program = words.next().context("$EDITOR is blank")?;
    let args = words.clone().collect::<Vec<_>>();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if !path.exists() {
        std::fs::write(&path, NEW_FILE).with_context(|| format!("writing {}", path.display()))?;
    }
    loop {
        let status = Command::new(program)
            .args(&args)
            .arg(&path)
            .status()
            .with_context(|| format!("running {program}"))?;
        if !status.success() {
            bail!("{program} exited with {status}");
        }
        match config::Config::load_from(&path) {
            Ok(_) => break,
            Err(e) => {
                eprintln!("{e}");
                if !ask_yes("the file does not parse — open it again? [y/N] ")? {
                    bail!(
                        "{} was left as written; fix it with `mdrv-oc config edit`",
                        path.display()
                    );
                }
            }
        }
    }
    out.emit(&json!({ "path": path }), || {
        println!("{}: ok", path.display())
    });
    Ok(())
}
