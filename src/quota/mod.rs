// ===========================================================================
// quota — LLM quota readings, as plugins.
//
// A *provider integration* is a small TOML spec (or a command that prints
// the same JSON): endpoint, where the key comes from, and how to read the
// answer. `mdrv-oc` itself only knows the pipeline every spec shares:
//
//   spec ──credentials──▶ http ──▶ interpret ──▶ QuotaSnapshot ──▶ format
//                                                      │
//                                                      ├── `quota status --json`
//                                                      ├── the guard (warn/stop)
//                                                      └── the arbiter (pick/switch)
//
// Adding a provider is adding a file under `quota.d/` — no Rust.
// ===========================================================================

pub mod arbiter;
pub mod credential;
pub mod format;
pub mod guard;
pub mod path;
pub mod snapshot;
pub mod source;
pub mod spec;
