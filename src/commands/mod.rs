// ---------------------------------------------------------------------------
// commands/mod.rs — handler modules for the CLI.
//
// `src/cli.rs` owns the clap definitions and the dispatch; each module here
// holds the handlers for one command family. `util` carries everything those
// handlers share (output mode, DB opening, prompts, formatting).
// ---------------------------------------------------------------------------

mod arbiter;
mod config;
mod project;
mod prompt;
mod quota;
mod session;
mod tui;
pub(crate) mod util;

pub(crate) use arbiter::{
    cmd_arbiter_explain, cmd_arbiter_fail, cmd_arbiter_pick, cmd_arbiter_plugin, cmd_arbiter_probe,
    cmd_arbiter_reset, cmd_arbiter_status, cmd_arbiter_switch,
};
pub(crate) use config::{
    cmd_config_apply, cmd_config_defaults, cmd_config_edit, cmd_config_get, cmd_config_path,
    cmd_config_set, cmd_config_unset,
};
pub(crate) use project::{cmd_project_list, cmd_project_show};
pub(crate) use prompt::{
    EditArgs, PromptArgs, cmd_daemon, cmd_daemon_status, cmd_prompt_cancel, cmd_prompt_edit,
    cmd_prompt_list, cmd_session_list_server, cmd_session_prompt, first_line,
};
pub(crate) use quota::{
    cmd_quota_check, cmd_quota_doctor, cmd_quota_history, cmd_quota_list, cmd_quota_spec_new,
    cmd_quota_status, cmd_quota_test, cmd_quota_watch,
};
pub(crate) use session::{
    cmd_session_export, cmd_session_import, cmd_session_inspect, cmd_session_list,
    cmd_session_move, cmd_session_show, cmd_session_sync,
};
pub(crate) use tui::{cmd_tui, cmd_tui_extract};
pub(crate) use util::{Output, open_db};
