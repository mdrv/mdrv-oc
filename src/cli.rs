// ===========================================================================
// cli.rs — the `mdrv-oc` command-line interface.
//
// Part of the *binary*, not the library: it lives in `src/` but is only pulled
// in by `src/main.rs` (`mod cli;`). That keeps `clap` out of the reusable core
// so the library stays embeddable.
//
// This file owns the clap command tree and the dispatch. The handlers live in
// `src/commands/` (one module per command family); `src/commands/util.rs`
// carries the shared output-mode / prompt / formatting plumbing.
// ===========================================================================

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use mdrv_oc as oc;

use crate::commands::{
    EditArgs, Output, PromptArgs, cmd_arbiter_explain, cmd_arbiter_fail, cmd_arbiter_pick,
    cmd_arbiter_plugin, cmd_arbiter_probe, cmd_arbiter_reset, cmd_arbiter_status,
    cmd_arbiter_switch, cmd_config_apply, cmd_config_defaults, cmd_config_edit, cmd_config_get,
    cmd_config_path, cmd_config_set, cmd_config_unset, cmd_daemon, cmd_daemon_status,
    cmd_project_list, cmd_project_show, cmd_prompt_cancel, cmd_prompt_edit, cmd_prompt_list,
    cmd_quota_check, cmd_quota_doctor, cmd_quota_history, cmd_quota_list, cmd_quota_spec_new,
    cmd_quota_status, cmd_quota_test, cmd_quota_watch, cmd_session_export, cmd_session_import,
    cmd_session_inspect, cmd_session_list, cmd_session_list_server, cmd_session_move,
    cmd_session_prompt, cmd_session_show, cmd_session_sync, cmd_tui, cmd_tui_extract, first_line,
    open_db,
};

// ---------------------------------------------------------------------------
// The command tree
// ---------------------------------------------------------------------------

/// `mdrv-oc` — inspect and manipulate the OpenCode SQLite database.
#[derive(Parser, Debug)]
#[command(
    name = "mdrv-oc",
    version,
    about = "OpenCode database tools, a prompt scheduler and an LLM quota guard",
    long_about = "OpenCode database tools, a prompt scheduler and an LLM quota guard.\n\
                  Move sessions between directories, schedule prompts to the running \
                  server, and watch LLM provider quotas — the quota guard warns running \
                  agents before the quota runs out. See README.md for background."
)]
pub struct Cli {
    /// Emit machine-readable JSON instead of human text.
    #[arg(short, long, global = true)]
    pub json: bool,

    /// Indented, pretty JSON (implies --json).
    #[arg(long, global = true)]
    pub pretty: bool,

    /// Suppress non-result commentary (progress, banners). JSON is unaffected.
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Path to `opencode.db`. Defaults to the auto-detected OpenCode data dir.
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Inspect or modify sessions.
    Session {
        #[command(subcommand)]
        action: SessionCommand,
    },

    /// Inspect projects.
    Project {
        #[command(subcommand)]
        action: ProjectCommand,
    },

    /// Check and report LLM provider quotas.
    Quota {
        #[command(subcommand)]
        action: QuotaCommand,
    },

    /// Pick and switch models by time of day and provider quota.
    Arbiter {
        #[command(subcommand)]
        action: ArbiterCommand,
    },

    /// Read or edit mdrv-oc's own TOML configuration.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },

    /// Print the carapace completion spec for this binary.
    ///
    /// Install it with:
    ///   mdrv-oc completion > ~/.config/carapace/specs/mdrv-oc.yaml
    Completion,

    /// Internal: emit dynamic completion candidates for the carapace spec.
    #[command(hide = true, name = "__complete")]
    Complete {
        /// What to complete: "sessions", "projects" or "prompts".
        what: String,
    },

    /// Run the prompt-scheduler daemon in the foreground.
    ///
    /// Watches the schedule queue and delivers due prompts to the running
    /// OpenCode server. Overdue one-shots fire late (once); failed deliveries
    /// retry every 60 s up to 10 times, then the job is marked `failed` (see
    /// `session prompt list`). Only one daemon can run per user — a second
    /// invocation exits with an error. `--once` fires what is due and exits.
    Daemon {
        /// Fire due prompts once and exit (no watch loop).
        #[arg(long)]
        once: bool,

        #[command(subcommand)]
        cmd: Option<DaemonCommand>,
    },

    /// Open the prompt-queue console — the Nushell script embedded in this
    /// binary (needs `nu` 0.118+ on PATH).
    ///
    /// A customized copy at <config>/mdrv-oc/console.nu (or the path in
    /// $MDRV_OC_CONSOLE) replaces the embedded one; `tui extract` writes one
    /// out. The console's actions call this exact binary via $MDRV_OC_BIN.
    Tui {
        /// Print the console's exit record (action, focus, values) after quitting
        #[arg(long)]
        debug: bool,
        #[command(subcommand)]
        cmd: Option<TuiCommand>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TuiCommand {
    /// Write the embedded console script out for customizing.
    Extract {
        /// Where to write it (default: ./console.nu).
        path: Option<PathBuf>,

        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SessionCommand {
    /// List sessions, newest first.
    List {
        /// How many sessions to show (default 20).
        #[arg(long, default_value_t = 20)]
        limit: u32,

        /// List from the running OpenCode background service (its HTTP API)
        /// instead of the local DB — what `opencode-sessions` in the old
        /// Nushell config did. Implies newest-first per project directory.
        #[arg(long)]
        server: bool,

        /// With --server: restrict to this project directory (default: all
        /// projects).
        #[arg(long, value_name = "DIR", requires = "server")]
        directory: Option<String>,
    },

    /// Show one session (exact id, id prefix, slug, or title substring),
    /// including model, agent, message count, cost and token usage.
    Show {
        /// Session selector: id, id prefix, slug, or title substring.
        session: String,
    },

    /// Change a session's directory (and optionally its project).
    #[command(visible_alias = "mv")]
    Move {
        /// Session selector: id, id prefix, slug, or title substring.
        session: String,

        /// New directory. If omitted, you are prompted for it interactively.
        directory: Option<String>,

        /// Also set `session.project_id` to this exact project id.
        #[arg(long, value_name = "ID")]
        project: Option<String>,

        /// Infer `project_id` from the new directory (worktree / link table).
        #[arg(long)]
        auto_project: bool,

        /// Also rewrite child sessions (`parent_id` = this session).
        #[arg(long)]
        children: bool,

        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,

        /// Skip the automatic `<db>.bak` backup.
        #[arg(long)]
        no_backup: bool,

        /// Print the planned change without writing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Export session(s) to portable JSON files via the `opencode` CLI.
    ///
    /// Pick sessions with selectors (id/prefix/slug/title), `--filter` (title
    /// or slug substring), or — with neither — an interactive multi-select
    /// menu. Each session becomes one self-describing file in --out, named
    /// `YYYY-MM-DD_<slug>_ses_<id8>.json[.zst]` (local-time session start;
    /// plain `.json` with --no-compress, or a custom name via --name / the
    /// interactive prompt). Re-exports converge: the out dir is indexed by
    /// the session ids found inside the files, a newer session overwrites
    /// its older copy, and equal/newer copies are skipped.
    Export {
        /// Session selector(s): id, id prefix, slug, or title substring.
        selectors: Vec<String>,

        /// Export every session whose slug/title contains TEXT (non-interactive).
        #[arg(long, value_name = "TEXT")]
        filter: Option<String>,

        /// Cap how many sessions the menu / --filter considers (0 = no cap).
        #[arg(long, default_value_t = 20)]
        limit: u32,

        /// Output directory for the export files (created if missing).
        /// Falls back to $MDRV_OC_OUT, then to the current directory.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,

        /// Custom file name (stem) for the export — single-session exports
        /// only. Sanitized; `.json[.zst]` is appended automatically.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,

        /// Write plain `.json` instead of zstd-compressed `.json.zst`.
        #[arg(long)]
        no_compress: bool,

        /// Path to the opencode binary to drive.
        #[arg(long, default_value = "opencode")]
        opencode_bin: PathBuf,

        /// Skip the bulk confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Import session export file(s) via the `opencode` CLI.
    ///
    /// Takes one or more export files or directories (a directory covers
    /// every `*.json` / `*.json.zst` inside it). `.json.zst` files are
    /// detected by magic bytes and decompressed transparently. The preview
    /// dedupes multiple files of the same session (newest wins), flags
    /// sessions already in the DB (stale re-imports are skipped by default),
    /// and then asks which rows to import. The imported session keeps its
    /// id, so `opencode -s <id>` resumes it; by default it is re-anchored to
    /// the project of the current working directory — override with --into.
    Import {
        /// Export file(s) or directory(ies) containing export files.
        files: Vec<PathBuf>,

        /// Re-anchor imported sessions to this directory's project instead
        /// of the current working directory.
        #[arg(long, value_name = "DIR")]
        into: Option<PathBuf>,

        /// Skip the confirmation prompt (imports the recommended set: new
        /// sessions plus files newer than the DB copy).
        #[arg(short = 'y', long)]
        yes: bool,

        /// Skip the automatic `<db>.bak` backup.
        #[arg(long)]
        no_backup: bool,

        /// Path to the opencode binary to drive.
        #[arg(long, default_value = "opencode")]
        opencode_bin: PathBuf,
    },

    /// Two-way convergence with a synced directory (pull, then push).
    ///
    /// DIR is your Unison/syncthing-shared export folder. `sync` indexes it
    /// the way `import` does, imports files that are newer than their DB
    /// copy (pull), then exports sessions that are newer than their on-disk
    /// copy (push). Everything already current is skipped, so running it on
    /// both devices after each sync converges them. A preview lists both
    /// directions before anything runs.
    Sync {
        /// The synced directory holding the export files.
        dir: PathBuf,

        /// Limit the push side to sessions whose slug/title contains TEXT.
        #[arg(long, value_name = "TEXT")]
        filter: Option<String>,

        /// Only push sessions that already have a copy in DIR — no new
        /// export files are created. (The pull side is always limited to
        /// DIR's contents.) Composes with --filter.
        #[arg(long)]
        existing: bool,

        /// Write plain `.json` for new exports instead of `.json.zst`.
        #[arg(long)]
        no_compress: bool,

        /// Skip the confirmation prompt (runs the recommended plan).
        #[arg(short = 'y', long)]
        yes: bool,

        /// Skip the automatic `<db>.bak` backup before the pull.
        #[arg(long)]
        no_backup: bool,

        /// Path to the opencode binary to drive.
        #[arg(long, default_value = "opencode")]
        opencode_bin: PathBuf,
    },

    /// Peek inside export file(s) or directory(ies) without importing.
    ///
    /// Prints what each `*.json[.zst]` export contains — session id, title,
    /// working directory, start date and size — read straight from the
    /// (transparently decompressed) file. `[in db]` flags sessions already
    /// present in the local database. Handles both the v1 and the v2 export
    /// layout, with no `opencode` subprocess and no DB writes.
    Inspect {
        /// Export file(s) or directory(ies) containing export files.
        paths: Vec<PathBuf>,
    },

    /// Send a prompt to a running OpenCode session — now or on a schedule.
    ///
    /// TEXT comes from the arguments, --file, or "-" (stdin). Without
    /// --at/--in the prompt is delivered immediately; with one of them it is
    /// queued for the `mdrv-oc daemon` to deliver when due. The server is
    /// discovered automatically from the running background service; override
    /// with --url or $MDRV_OC_SERVER_URL.
    ///
    /// Quirk: a prompt whose *first word* is literally `list` or `cancel` is
    /// parsed as a subcommand — use --file for that text.
    #[command(visible_alias = "say")]
    Prompt {
        /// Prompt text ("-" = read stdin).
        text: Vec<String>,

        /// Read the prompt text from this file ("-" = stdin).
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,

        /// Target session: exact id or unique id prefix. Omit to pick
        /// interactively from the server's session list. Incompatible with
        /// --new (which creates a session instead of finding one).
        #[arg(short, long, value_name = "ID", conflicts_with = "new")]
        session: Option<String>,

        /// Create a new session in --dir and deliver the prompt as its first
        /// turn: delivery runs `opencode run` in that directory, so no running
        /// server is needed at schedule or delivery time.
        #[arg(long)]
        new: bool,

        /// Directory for --new: the OpenCode project the new session belongs
        /// to. Validated when the prompt is scheduled.
        #[arg(long, value_name = "DIR", requires = "new")]
        dir: Option<PathBuf>,

        /// Title for the session created by --new.
        #[arg(long, value_name = "TITLE", requires = "new")]
        title: Option<String>,

        /// Deliver at this local time: RFC3339, "YYYY-MM-DD HH:MM", "HH:MM"
        /// (today if still future, else tomorrow), or "tomorrow HH:MM".
        #[arg(long, value_name = "WHEN")]
        at: Option<String>,

        /// Deliver after this duration: 90s, 45m, 2h, 1d, 1h30m.
        #[arg(long = "in", value_name = "DURATION")]
        in_: Option<String>,

        /// Switch the session to this agent before prompting.
        #[arg(long)]
        agent: Option<String>,

        /// Switch the session to this model (PROVIDER/ID) before prompting.
        #[arg(long, value_name = "PROVIDER/ID")]
        model: Option<String>,

        /// OpenCode server URL override (else $MDRV_OC_SERVER_URL, else the
        /// running service's registration file).
        #[arg(long, value_name = "URL")]
        url: Option<String>,

        #[command(subcommand)]
        cmd: Option<PromptCommand>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectCommand {
    /// List all known projects.
    List,

    /// Show one project by exact id.
    Show { id: String },
}

#[derive(Subcommand, Debug)]
pub enum PromptCommand {
    /// List scheduled and recent prompts (pending first, then finished).
    List,

    /// Cancel a pending scheduled prompt (id or unique id prefix).
    Cancel {
        /// The job id shown by `session prompt list` (or a unique prefix).
        id: String,
    },

    /// Change the text, target session, or due time of a pending prompt.
    ///
    /// The server is consulted for --session when it is reachable: a new id
    /// must match exactly or by unique prefix, as at creation. With no server
    /// the id is accepted unvalidated. Edits are refused for a job that is
    /// being delivered right now, and for one that is already finished.
    Edit {
        /// The job id shown by `session prompt list` (or a unique prefix).
        id: String,

        /// Replacement prompt text.
        #[arg(long, value_name = "TEXT", conflicts_with = "file")]
        text: Option<String>,

        /// Replacement prompt text read from this file ("-" = stdin).
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,

        /// New target session: exact id or unique id prefix.
        #[arg(short, long, value_name = "ID")]
        session: Option<String>,

        /// New due time (same forms as `session prompt --at`).
        #[arg(long, value_name = "WHEN", conflicts_with = "in_")]
        at: Option<String>,

        /// New due time as a duration from now (90s, 45m, 2h, 1d).
        #[arg(long = "in", value_name = "DURATION")]
        in_: Option<String>,

        /// OpenCode server URL override (else $MDRV_OC_SERVER_URL, else the
        /// running service's registration file).
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },
}

/// `mdrv-oc daemon <subcommand>` — none means run the daemon.
#[derive(Debug, clap::Subcommand)]
pub enum DaemonCommand {
    /// Whether the daemon is running, what its queue holds, what the guard did.
    Status,
}

/// `mdrv-oc arbiter <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum ArbiterCommand {
    /// Evaluate the policy now and print the model it picks.
    ///
    /// Exit code: 0 a model was picked, 5 nothing qualifies.
    Pick {
        /// Evaluate at another time ("13:00", "2027-01-04 13:00", "in 2h").
        /// A dry run of the schedule: the daemon's held-out state is not
        /// applied.
        #[arg(long, value_name = "WHEN")]
        at: Option<String>,
    },

    /// The same decision with every candidate's verdict and reasons.
    Explain {
        /// Evaluate at another time, as with `pick --at`.
        #[arg(long, value_name = "WHEN")]
        at: Option<String>,
    },

    /// What the daemon is doing: the pick, the defaults patched for new
    /// sessions, sessions moved or left alone, providers held out.
    Status {
        /// Read only what the daemon last stored; never waits on a provider.
        #[arg(long)]
        offline: bool,
    },

    /// Forget what the arbiter remembers.
    Reset {
        /// Only this session's history (by id); default: everything.
        session: Option<String>,

        /// Also return the agents' default model to what it was before the
        /// arbiter patched it.
        #[arg(long)]
        restore_config: bool,
    },

    /// Take a provider out when its calls fail — the moment retries start
    /// failing, before any usage endpoint can say so. Sessions on it are
    /// moved off and the pick skips it until the mark expires.
    Fail {
        /// The provider as configured under [arbiter.providers].
        provider: String,

        /// Keep it out this many minutes (default 10).
        #[arg(long, value_name = "MINUTES")]
        minutes: Option<i64>,

        /// Keep it out until a probe succeeds — no expiry, recovery is
        /// proven by a minimal request every `arbiter.probe_interval_secs`.
        #[arg(long, conflicts_with = "minutes")]
        probe: bool,

        /// Why, recorded in the log and shown in `status`.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,

        /// Put it back in ahead of the mark.
        #[arg(long)]
        clear: bool,
    },

    /// Send one minimal probe request to a provider now — the request the
    /// daemon repeats while a provider is held, to see whether it is back.
    ///
    /// Exit code: 0 the provider answered, 4 it did not.
    Probe {
        /// The provider as configured under [arbiter.providers].
        provider: String,
    },

    /// Move a session to another allowlisted model, or to whatever the
    /// arbiter currently picks (no --to). This is what agents and the
    /// failover plugin call; idempotent — a session already on the target
    /// is left alone.
    Switch {
        /// The model to move to, as PROVIDER/MODEL (OpenCode's spelling).
        /// Without it: the arbiter's current pick.
        #[arg(long, value_name = "MODEL")]
        to: Option<String>,

        /// The session to move (id or unique prefix); default: the active
        /// session of the current directory.
        #[arg(long, value_name = "ID")]
        session: Option<String>,

        /// Why, recorded in the log and included in the session's notice.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },

    /// Install the failover plugin into OpenCode's plugin directory
    /// (~/.config/opencode/plugins/). OpenCode picks plugins up on reload.
    Plugin {
        /// Write the plugin here instead of OpenCode's default directory.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// Overwrite an existing plugin file.
        #[arg(long)]
        force: bool,
    },
}

/// When `--color` should paint. `auto` follows the terminal and $NO_COLOR.
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum QuotaCommand {
    /// Ask the selected providers now, store the readings, render them.
    ///
    /// Exit code: 0 ok, 3 warn (at warn_pct), 4 stop (at stop_pct),
    /// 5 unknown — so scripts and status bars can branch without parsing.
    Check {
        /// Providers by id, alias or unique id prefix; default: all.
        providers: Vec<String>,

        /// Show every window in the line, not just the display-worthy ones.
        #[arg(long)]
        all: bool,

        /// Which template to render, by name: line, detail, warn or stop.
        #[arg(long, value_name = "NAME", default_value = "line")]
        format: String,

        /// Render this template text instead ({label} {pct} {bar} …).
        #[arg(long, value_name = "TEMPLATE", conflicts_with = "format")]
        template: Option<String>,

        /// When to colour the output: auto, always or never.
        #[arg(long, value_name = "WHEN", default_value = "auto")]
        color: ColorChoice,
    },

    /// Show the last stored readings; refresh what is older than --max-age
    /// (default: the provider's refresh interval) unless --offline.
    ///
    /// Exit code as with `quota check`.
    Status {
        /// Providers by id, alias or unique id prefix; default: all.
        providers: Vec<String>,

        /// Never ask a provider, even when a stored reading is old.
        #[arg(long)]
        offline: bool,

        /// Refresh readings older than this many seconds.
        #[arg(long, value_name = "SECS")]
        max_age: Option<u64>,

        /// Which template to render, by name: line, detail, warn or stop.
        #[arg(long, value_name = "NAME", default_value = "line")]
        format: String,

        /// Render this template text instead ({label} {pct} {bar} …).
        #[arg(long, value_name = "TEMPLATE", conflicts_with = "format")]
        template: Option<String>,

        /// When to colour the output: auto, always or never.
        #[arg(long, value_name = "WHEN", default_value = "auto")]
        color: ColorChoice,
    },

    /// Show the kept primary-window readings as a sparkline summary.
    History {
        /// Providers by id, alias or unique id prefix; default: all.
        providers: Vec<String>,

        /// Only include readings from the last this many hours (max kept: 24).
        #[arg(long, value_name = "HOURS", default_value_t = 24)]
        hours: u64,
    },

    /// Refresh due providers and redraw on a timer (Ctrl-C to stop).
    ///
    /// The display tick is independent of each provider's fetch interval,
    /// so countdowns and burn rates move without hammering the APIs.
    Watch {
        /// Providers by id, alias or unique id prefix; default: all.
        providers: Vec<String>,

        /// Seconds between redraws.
        #[arg(long, value_name = "SECS", default_value_t = 5)]
        interval: u64,

        /// Which template to render, by name: line, detail, warn or stop.
        #[arg(long, value_name = "NAME", default_value = "line")]
        format: String,

        /// Render this template text instead ({label} {pct} {bar} …).
        #[arg(long, value_name = "TEMPLATE", conflicts_with = "format")]
        template: Option<String>,

        /// When to colour the output: auto, always or never.
        #[arg(long, value_name = "WHEN", default_value = "auto")]
        color: ColorChoice,

        /// Stop after this many frames (default: run until interrupted).
        #[arg(long, value_name = "N")]
        count: Option<u32>,
    },

    /// List the quota sources in effect: built-ins, spec files, commands.
    List,

    /// Try a spec: interpret a recorded response (--fixture) or fetch for
    /// real. Prints the snapshot; exit code as with `quota check`.
    Test {
        /// Path to a provider spec (a .toml file).
        #[arg(long, value_name = "FILE")]
        spec: PathBuf,

        /// Interpret this recorded response body instead of fetching.
        #[arg(long, value_name = "FILE")]
        fixture: Option<PathBuf>,

        /// HTTP status to report for --fixture.
        #[arg(
            long,
            value_name = "STATUS",
            default_value_t = 200,
            requires = "fixture"
        )]
        http_status: u16,

        /// When to colour the output: auto, always or never.
        #[arg(long, value_name = "WHEN", default_value = "auto")]
        color: ColorChoice,
    },

    /// Audit a spec against a real fetch (or a recorded response): every
    /// path the spec declares is checked against the body, path by path,
    /// plus the verdict of a full interpretation. The tool for writing or
    /// debugging a provider spec.
    ///
    /// SOURCE is a provider id (or unique prefix), an alias, or a path to
    /// a spec TOML file. Exit code: 0 the response filled the spec, 1 the
    /// spec failed against this response.
    Doctor {
        #[command(flatten)]
        args: DoctorArgs,
    },

    /// Writing a provider spec: start from a scaffold, audit it against a
    /// real response.
    Spec {
        #[command(subcommand)]
        cmd: SpecCommand,
    },
}

/// The arguments of `quota doctor`, shared with `quota spec doctor`.
#[derive(Debug, clap::Args)]
pub struct DoctorArgs {
    /// Provider id, alias, or spec file path.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub source: Option<String>,

    /// Audit every configured source (specs and command plugins).
    #[arg(long)]
    pub all: bool,

    /// Audit this recorded response body instead of fetching.
    #[arg(long, value_name = "FILE")]
    pub fixture: Option<PathBuf>,

    /// HTTP status to report for --fixture.
    #[arg(
        long,
        value_name = "STATUS",
        default_value_t = 200,
        requires = "fixture"
    )]
    pub http_status: u16,
}

/// `mdrv-oc quota spec <subcommand>`.
#[derive(Debug, clap::Subcommand)]
pub enum SpecCommand {
    /// Write a commented starting spec for a new provider under quota.d/.
    /// The file parses as it is; the work is pointing the window at the
    /// real response, with `quota spec doctor` as the checklist.
    New {
        /// New provider id: lowercase letters, digits and dashes.
        id: String,

        /// The quota endpoint.
        #[arg(long, value_name = "URL")]
        url: String,

        /// Short label for the status line (default: the id).
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,

        /// Overwrite an existing spec file.
        #[arg(long)]
        force: bool,
    },

    /// The same audit as `quota doctor`, spelled from the spec's side.
    Doctor {
        #[command(flatten)]
        args: DoctorArgs,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print the config file path (it may not exist yet).
    Path,

    /// Print one value by dotted key; exit 1 when unset.
    Get {
        /// Dotted key such as `quota.providers.zaleris.warn_pct`.
        key: String,
    },

    /// Set one value by dotted key; VALUE is parsed as a TOML value, so
    /// numbers stay numbers and `["bun", "run", "kiro.ts"]` is an array.
    Set {
        /// Dotted key such as `quota.interval_secs`.
        key: String,

        /// The new value, as TOML.
        value: String,
    },

    /// Remove one key (no-op when it is already absent).
    Unset {
        /// Dotted key such as `quota.providers.kiro.enabled`.
        key: String,
    },

    /// Print the built-in defaults as JSON — what every unset key falls
    /// back to, straight from the binary so a UI cannot drift from it.
    Defaults,

    /// Open the file in $VISUAL/$EDITOR and parse it on the way out.
    Edit,

    /// Replace the file with a whole document (a draft) once it parses as a
    /// whole. The previous file is kept beside it as `config.toml.bak`.
    Apply {
        /// The draft: a complete config document.
        #[arg(long)]
        file: PathBuf,

        /// The untouched copy the draft was taken from. When the live file
        /// no longer matches it, nothing is written.
        #[arg(long)]
        base: Option<PathBuf>,

        /// Check the draft and report; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// The single entry point called by `main`. Returning `anyhow::Result<()>`
/// means an `Err(e)` bubbles up and `main` prints it + exits non-zero.
pub fn run(cli: Cli) -> Result<()> {
    let output = Output::from_flags(cli.json, cli.pretty, cli.quiet);
    let Some(command) = cli.command else {
        return cmd_bare();
    };

    match command {
        Command::Session { action } => match action {
            SessionCommand::List {
                limit,
                server,
                directory,
            } => {
                if server {
                    cmd_session_list_server(directory.as_deref(), limit, output)?
                } else {
                    let db = open_db(cli.db.as_deref())?;
                    cmd_session_list(&db, limit, output)?
                }
            }
            SessionCommand::Show { session } => {
                let db = open_db(cli.db.as_deref())?;
                cmd_session_show(&db, &session, output)?
            }
            SessionCommand::Move {
                session,
                directory,
                project,
                auto_project,
                children,
                yes,
                no_backup,
                dry_run,
            } => cmd_session_move(
                cli.db.as_deref(),
                &session,
                directory,
                project,
                auto_project,
                children,
                yes,
                no_backup,
                dry_run,
                output,
            )?,
            SessionCommand::Export {
                selectors,
                filter,
                limit,
                out,
                name,
                no_compress,
                opencode_bin,
                yes,
            } => cmd_session_export(
                cli.db.as_deref(),
                selectors,
                filter,
                limit,
                out,
                !no_compress,
                &opencode_bin,
                name,
                yes,
                cli.quiet,
                output,
            )?,
            SessionCommand::Import {
                files,
                into,
                yes,
                no_backup,
                opencode_bin,
            } => cmd_session_import(
                cli.db.as_deref(),
                files,
                into,
                yes,
                no_backup,
                &opencode_bin,
                cli.quiet,
                output,
            )?,
            SessionCommand::Sync {
                dir,
                filter,
                existing,
                no_compress,
                yes,
                no_backup,
                opencode_bin,
            } => cmd_session_sync(
                cli.db.as_deref(),
                dir,
                filter,
                existing,
                !no_compress,
                yes,
                no_backup,
                &opencode_bin,
                cli.quiet,
                output,
            )?,
            SessionCommand::Inspect { paths } => {
                cmd_session_inspect(cli.db.as_deref(), paths, output)?
            }
            SessionCommand::Prompt {
                text,
                file,
                session,
                new,
                dir,
                title,
                at,
                in_,
                agent,
                model,
                url,
                cmd,
            } => match cmd {
                Some(PromptCommand::List) => cmd_prompt_list(output)?,
                Some(PromptCommand::Cancel { id }) => cmd_prompt_cancel(&id, output)?,
                Some(PromptCommand::Edit {
                    id,
                    text,
                    file,
                    session,
                    at,
                    in_,
                    url,
                }) => cmd_prompt_edit(
                    EditArgs {
                        id,
                        text,
                        file,
                        session,
                        at,
                        in_,
                        url,
                    },
                    output,
                )?,
                None => cmd_session_prompt(PromptArgs {
                    text,
                    file,
                    session,
                    new,
                    dir,
                    title,
                    at,
                    in_,
                    agent,
                    model,
                    url,
                })?,
            },
        },
        Command::Project { action } => match action {
            ProjectCommand::List => {
                let db = open_db(cli.db.as_deref())?;
                cmd_project_list(&db, output)?
            }
            ProjectCommand::Show { id } => {
                let db = open_db(cli.db.as_deref())?;
                cmd_project_show(&db, &id, output)?
            }
        },
        Command::Completion => {
            // Baked at compile time so the spec always matches this binary.
            print!("{}", include_str!("../specs/mdrv-oc.yaml"));
        }
        Command::Arbiter { action } => match action {
            ArbiterCommand::Pick { at } => {
                let code = cmd_arbiter_pick(at.as_deref(), output)?;
                exit_with(code);
            }
            ArbiterCommand::Explain { at } => {
                let code = cmd_arbiter_explain(at.as_deref(), output)?;
                exit_with(code);
            }
            ArbiterCommand::Status { offline } => cmd_arbiter_status(offline, output)?,
            ArbiterCommand::Reset {
                session,
                restore_config,
            } => {
                cmd_arbiter_reset(session.as_deref(), restore_config, output)?;
            }
            ArbiterCommand::Fail {
                provider,
                minutes,
                probe,
                reason,
                clear,
            } => {
                cmd_arbiter_fail(&provider, minutes, probe, reason.as_deref(), clear, output)?;
            }
            ArbiterCommand::Probe { provider } => {
                let code = cmd_arbiter_probe(&provider, output)?;
                exit_with(code);
            }
            ArbiterCommand::Switch {
                to,
                session,
                reason,
            } => {
                cmd_arbiter_switch(to.as_deref(), session.as_deref(), reason.as_deref(), output)?;
            }
            ArbiterCommand::Plugin { dir, force } => {
                cmd_arbiter_plugin(dir.as_deref(), force, output)?;
            }
        },
        Command::Quota { action } => match action {
            QuotaCommand::Check {
                providers,
                all,
                format,
                template,
                color,
            } => {
                let code = cmd_quota_check(
                    &providers,
                    all,
                    &format,
                    template.as_deref(),
                    colour_on(color),
                    output,
                )?;
                exit_with(code);
            }
            QuotaCommand::Status {
                providers,
                offline,
                max_age,
                format,
                template,
                color,
            } => {
                let code = cmd_quota_status(
                    &providers,
                    offline,
                    max_age,
                    &format,
                    template.as_deref(),
                    colour_on(color),
                    output,
                )?;
                exit_with(code);
            }
            QuotaCommand::History { providers, hours } => {
                cmd_quota_history(&providers, hours, output)?;
            }
            QuotaCommand::Watch {
                providers,
                interval,
                format,
                template,
                color,
                count,
            } => {
                let code = cmd_quota_watch(
                    &providers,
                    interval,
                    &format,
                    template.as_deref(),
                    colour_on(color),
                    count,
                    output,
                )?;
                exit_with(code);
            }
            QuotaCommand::List => cmd_quota_list(output)?,
            QuotaCommand::Test {
                spec,
                fixture,
                http_status,
                color,
            } => {
                let code = cmd_quota_test(
                    &spec,
                    fixture.as_deref(),
                    http_status,
                    colour_on(color),
                    output,
                )?;
                exit_with(code);
            }
            QuotaCommand::Doctor { args }
            | QuotaCommand::Spec {
                cmd: SpecCommand::Doctor { args },
            } => {
                let code = cmd_quota_doctor(
                    args.source.as_deref(),
                    args.all,
                    args.fixture.as_deref(),
                    args.http_status,
                    output,
                )?;
                exit_with(code);
            }
            QuotaCommand::Spec {
                cmd:
                    SpecCommand::New {
                        id,
                        url,
                        label,
                        force,
                    },
            } => cmd_quota_spec_new(&id, &url, label.as_deref(), force, output)?,
        },
        Command::Config { action } => match action {
            ConfigCommand::Path => cmd_config_path()?,
            ConfigCommand::Get { key } => cmd_config_get(&key, output)?,
            ConfigCommand::Set { key, value } => cmd_config_set(&key, &value)?,
            ConfigCommand::Unset { key } => cmd_config_unset(&key)?,
            ConfigCommand::Defaults => cmd_config_defaults(output)?,
            ConfigCommand::Edit => cmd_config_edit(output)?,
            ConfigCommand::Apply {
                file,
                base,
                dry_run,
            } => cmd_config_apply(&file, base.as_deref(), dry_run, output)?,
        },
        Command::Complete { what } => cmd_complete(cli.db.as_deref(), &what)?,
        Command::Daemon { once, cmd } => match cmd {
            Some(DaemonCommand::Status) => cmd_daemon_status(output)?,
            None => cmd_daemon(once)?,
        },
        Command::Tui { cmd, debug } => match cmd {
            None => exit_with(cmd_tui(None, debug)?),
            Some(TuiCommand::Extract { path, force }) => cmd_tui_extract(path, force)?,
        },
    }
    Ok(())
}

/// Resolve `--color` against the environment.
fn colour_on(choice: ColorChoice) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            std::env::var_os("NO_COLOR").is_none()
                && std::env::var("TERM").is_ok_and(|term| term != "dumb")
                && std::io::IsTerminal::is_terminal(&std::io::stdout())
        }
    }
}

/// Quota commands exit with the worst level's code (3 warn, 4 stop, 5
/// unknown) so scripts and status bars can branch without parsing text.
fn exit_with(code: i32) -> ! {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

/// `mdrv-oc` with no arguments prints the long help and exits 2, so shell
/// snippets that only want to discover the CLI keep working. `help` is still
/// an explicit subcommand.
fn cmd_bare() -> Result<()> {
    let help = <Cli as clap::CommandFactory>::command().render_long_help();
    eprint!("{help}");
    std::process::exit(2);
}

// ---------------------------------------------------------------------------
// completion helpers
// ---------------------------------------------------------------------------

/// Hidden `__complete` handler — prints `value\tdescription` candidates for the
/// carapace `$()` exec macro (see specs/mdrv-oc.yaml). Runs on every TAB, so
/// it stays fast (single SQLite query) and fails *silently* (a missing DB
/// completes to nothing rather than surfacing a red error candidate).
fn cmd_complete(override_path: Option<&std::path::Path>, what: &str) -> Result<()> {
    if !matches!(
        what,
        "sessions" | "projects" | "prompts" | "providers" | "configkeys"
    ) {
        return Ok(());
    }
    if what == "providers" {
        // Quota sources come from the config, not the database.
        let Ok(cfg) = oc::config::Config::load() else {
            return Ok(());
        };
        let Ok(path) = oc::config::config_path() else {
            return Ok(());
        };
        let Ok(sources) = oc::quota::source::load(&cfg, &path) else {
            return Ok(());
        };
        for source in &sources {
            let kind = match source {
                oc::quota::source::Source::Spec(_) => "spec",
                oc::quota::source::Source::Command(_) => "command",
            };
            println!(
                "{}\t{}",
                source.id(),
                sanitize_desc(&format!("{} ({kind})", source.label()))
            );
        }
        return Ok(());
    }
    if what == "configkeys" {
        // Editable dotted keys for `config get/set/unset`; per-provider keys
        // mirror the sources actually in effect.
        for (key, desc) in [
            (
                "quota.interval_secs",
                "seconds between fetches (default 60)",
            ),
            ("quota.warn_pct", "warn threshold in percent (default 97)"),
            ("quota.stop_pct", "stop threshold in percent (default 99)"),
            (
                "quota.warn_minutes",
                "warn when fewer minutes remain at the current burn rate (off)",
            ),
            (
                "quota.stop_minutes",
                "stop when fewer minutes remain at the current burn rate (off)",
            ),
            (
                "quota.spec_dir",
                "directory for user spec files (default quota.d)",
            ),
            ("quota.format.line", "one-line template"),
            ("quota.format.detail", "multi-line template"),
            (
                "quota.format.warn",
                "template printed at the warn threshold",
            ),
            (
                "quota.format.stop",
                "template printed at the stop threshold",
            ),
        ] {
            println!("{key}\t{desc}");
        }
        let Ok(cfg) = oc::config::Config::load() else {
            return Ok(());
        };
        let Ok(path) = oc::config::config_path() else {
            return Ok(());
        };
        if let Ok(sources) = oc::quota::source::load(&cfg, &path) {
            for source in &sources {
                for (leaf, desc) in [
                    ("enabled", "turn this source off"),
                    ("interval_secs", "seconds between fetches"),
                    ("warn_pct", "warn threshold override"),
                    ("stop_pct", "stop threshold override"),
                    ("warn_minutes", "warn with fewer minutes left (override)"),
                    ("stop_minutes", "stop with fewer minutes left (override)"),
                ] {
                    println!(
                        "quota.providers.{}.{}\t{} — {desc}",
                        source.id(),
                        leaf,
                        sanitize_desc(source.label())
                    );
                }
            }
        }
        return Ok(());
    }
    if what == "prompts" {
        // Queued prompts come from the schedule file, not the database.
        let Ok(queue) = oc::schedule::Queue::load() else {
            return Ok(());
        };
        for job in queue.jobs.iter().filter(|job| {
            matches!(
                job.state,
                oc::schedule::JobState::Pending | oc::schedule::JobState::Delivering
            )
        }) {
            println!("{}\t{}", job.id, sanitize_desc(&first_line(&job.text, 60)));
        }
        return Ok(());
    }
    let db = match open_db(override_path) {
        Ok(db) => db,
        Err(_) => return Ok(()),
    };
    match what {
        "sessions" => {
            for s in oc::session::list(&db, 500)? {
                println!(
                    "{}\t{}",
                    s.id,
                    sanitize_desc(&format!("{} — {}", s.slug, s.title))
                );
            }
        }
        "projects" => {
            for p in oc::project::list(&db)? {
                println!(
                    "{}\t{}",
                    p.id,
                    sanitize_desc(&p.worktree.display().to_string())
                );
            }
        }
        _ => {}
    }
    Ok(())
}

/// Collapse tabs/newlines in a candidate description — carapace parses the
/// first tab as the value/description separator, so stray tabs would corrupt
/// the candidate list.
fn sanitize_desc(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            _ => c,
        })
        .collect()
}
