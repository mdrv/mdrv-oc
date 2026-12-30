// ---------------------------------------------------------------------------
// commands/config.rs — `mdrv-oc config`: the path of mdrv-oc's own TOML file
// and dotted-key get/set/unset on it. Edits go through `config::set_value`,
// which preserves comments and layout and re-validates the whole document
// before writing, so a typo can never corrupt the file.
// ---------------------------------------------------------------------------

use anyhow::{Context, Result};

use mdrv_oc::config;

use super::Output;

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
