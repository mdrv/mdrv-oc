// ---------------------------------------------------------------------------
// commands/tui.rs — handlers for `mdrv-oc tui`. The library side (script
// resolution, extraction, spawning nushell) lives in src/tui.rs.
// ---------------------------------------------------------------------------

use std::path::PathBuf;

use anyhow::{Context, Result};

use mdrv_oc::tui;

/// Run the console. `None` means "resolve normally" (customized copy or the
/// embedded script); the child's exit code becomes this process's exit code.
pub(crate) fn cmd_tui(script: Option<PathBuf>, debug: bool) -> Result<i32> {
    let source = tui::resolve(script.as_deref())?;
    let path = tui::script_for_running(&source)?;
    let bin = std::env::current_exe().context("could not locate the running mdrv-oc binary")?;
    Ok(tui::run(&path, &bin, debug)?)
}

/// Write the embedded script out for customizing.
pub(crate) fn cmd_tui_extract(path: Option<PathBuf>, force: bool) -> Result<()> {
    let target = path.unwrap_or_else(|| PathBuf::from("console.nu"));
    tui::write_script(&target, force)?;
    println!("wrote {}", target.display());
    println!(
        "edit it freely, then run `nu {}` directly",
        target.display()
    );
    match tui::config_console_path() {
        Ok(hint) => {
            println!(
                "or let `mdrv-oc tui` pick it up: move it to {}",
                hint.display()
            );
            println!("(or export $MDRV_OC_CONSOLE=<path> to keep it anywhere)");
        }
        Err(_) => println!("or export $MDRV_OC_CONSOLE=<path> to point `mdrv-oc tui` at it"),
    }
    Ok(())
}
