# Quota in `mdrv-oc` — research and design proposal

Status: **proposal, not implemented** (2026-12-30). Written after reading
`/g/oc-quota`, `/g/herdr-oc-quota`, `/g/mdrv-oq` in full and probing the
OpenCode v2.6.7 service on this machine. Numbers and JSON below are copied from
live responses unless marked otherwise.

## 1. Goal

1. `mdrv-oc` can check LLM quota for the providers this machine runs agents on
   (Z.AI first; new: Zaleris, OpenKodo; more later).
2. A provider integration is a **plugin / separate component** — adding one
   must not grow the core.
3. Endpoint, parser and the **text design** of what is shown are user
   definable.
4. **Quota guard**: warn _running_ agents to stop before the quota is gone
   (target: 97 % used) instead of brute-forcing until requests fail.

## 2. What exists today

|           | `oc-quota`                                           | `herdr-oc-quota`                            | `mdrv-oq`                                 |
| --------- | ---------------------------------------------------- | ------------------------------------------- | ----------------------------------------- |
| Stack     | TypeScript on Bun, no build (`quota.ts` 1 109 lines) | Rust, single file (`src/main.rs` 634 lines) | NSH app, Rust core + Android Java service |
| Providers | 6: zai, copilot, kimi, neuralwatt, kiro, ollama      | 1: Z.AI                                     | 1: Z.AI                                   |
| Surface   | OpenCode TUI toast on turn end + CLI                 | Herdr tab-bar segment                       | tray + dashboard + Android                |
| Config    | none                                                 | `~/.config/herdr/oc-quota.toml`             | Turso `settings.db`                       |
| Tests     | none (`tsc --noEmit` only)                           | 421-line shell suite with mock server       | ~38 unit tests, no CI run                 |
| State     | stateless                                            | snapshot + flock + staleness                | snapshot + threshold re-arm               |

The same Z.AI logic exists three times with three variants of the credential
SQL. `oc-quota` fuses fetch + parse + format (`makeRequestWithProvider`
returns rendered strings) and asserts `find(...)!` on `TOKENS_LIMIT`, which
throws the moment a plan returns a different limit type. Nothing is pluggable
anywhere: every provider is an `if` branch.

Useful pieces worth keeping: the credential lookup (v2 DB `integration_id` /
legacy `connector_id`, `active` NULL treated as active, OAuth `access` token
used as the key), the snapshot store (atomic tmp + rename, `flock`, stale =
2 × interval), the one-line renderer (U+2800 right margin survives Herdr's
trimming), the once-per-reset-cycle alert re-arm.

## 3. Providers

### Z.AI (`zai-coding-plan`, aliases `zai-coding-sleev` → `canonical: zai-coding-plan`)

`GET https://api.z.ai/api/monitor/usage/quota/limit`, header
`Authorization: <key>` — **raw key, no `Bearer`**. Live response of this
account (plan `lite`):

```json
{
	"code": 200,
	"msg": "Operation successful",
	"success": true,
	"data": {
		"level": "lite",
		"limits": [
			{
				"type": "TIME_LIMIT",
				"unit": 5,
				"number": 1,
				"usage": 100,
				"currentValue": 0,
				"remaining": 100,
				"percentage": 0,
				"nextResetTime": 1800265257998,
				"usageDetails": [
					{ "modelCode": "search-prime", "usage": 0 },
					{ "modelCode": "web-reader", "usage": 0 },
					{ "modelCode": "zread", "usage": 0 }
				]
			},
			{
				"type": "TOKENS_LIMIT",
				"unit": 3,
				"number": 5,
				"percentage": 7,
				"nextResetTime": 1798616886541
			}
		]
	}
}
```

- `percentage` is **used** percent. `nextResetTime` is epoch **ms**.
- `TOKENS_LIMIT` with `unit:3, number:5` = the 5-hour window.
- `TIME_LIMIT` is a tool quota (search / web-reader / zread), not tokens —
  it must not be mistaken for the dev quota.
- Other plans return `CREDIT_LIMIT` entries instead: `unit:3` = 5-hour,
  `unit:6` = weekly, with `currentValue` / `usage` / `remaining`
  (`ausum197/zai-usage` SKILL.md). The parser therefore selects **by `type`
  and `unit`**, never "first entry".
- Errors: HTTP 200 with `data` missing and `msg` set (`{"code":N,"msg":...}`).
- Credentials: OpenCode store `zai-coding-plan` (row has `active = NULL` on
  this machine), then `ZAI_API_KEY`, then `ZHIPU_API_KEY`.

### OpenKodo (`openkodo`) — documented at <https://openkodo.ai/docs/api>

`GET https://api.openkodo.ai/api/plugin/usage`, `Authorization: Bearer ok_live_…`
("Subscription usage (for quota plugins)"):

```json
{
	"api_version": 1,
	"plan": "Pro",
	"plan_code": "pro",
	"plan_used_pct": 19.3,
	"window_5h_used_pct": 94.4,
	"window_7d_used_pct": 38.6,
	"resets_5h_at": "2026-11-30T16:11:44Z",
	"resets_7d_at": "2026-12-07T10:02:22Z",
	"period_end": "2026-12-30T10:02:22Z",
	"...": "credits_*_micros, requests_5h, model_windows[]"
}
```

Three windows, all `*_used_pct` are 0–100 used. Cached 10 s server-side;
**60 requests/min**, above that `429` + `Retry-After` → poll every 30 s or
slower. Unknown fields must be ignored (`api_version` may grow). Not yet an
OpenCode provider on this machine (no credential row, not in
`opencode.jsonc`), so the credential comes from `OPENKODO_API_KEY` until it is.

### Zaleris (`zaleris`) — <https://ai.zaleris.com/docs>

`GET https://ai.zaleris.com/v1/balance`, `Authorization: Bearer zl_…`:
"remaining daily plan coins, exchanged coins, RPM limit, and reset
timestamp". Coins reset at 00:00 UTC; `insufficient_coins` is a `429`.
**The JSON shape is still unknown** — the key is not in this machine's
`opencode.jsonc`, so `/v1/balance` could not be called. This is the first
real user of the custom parser: once a response is captured, the spec is a
data file, not code.

### Already written in `oc-quota`, portable as specs / plugins

| Provider       | Request                                                                                                           | Fits a declarative spec?        |
| -------------- | ----------------------------------------------------------------------------------------------------------------- | ------------------------------- |
| GitHub Copilot | `GET api.github.com/copilot_internal/user`, `Authorization: token <key>` → `quota_snapshots.premium_interactions` | yes                             |
| Kimi           | `GET api.kimi.com/coding/v1/usages`, Bearer → `usage` + `limits[]` (weekly + minute window)                       | yes (two windows)               |
| Neuralwatt     | `GET api.neuralwatt.com/v1/quota`, Bearer → `balance`, `subscription`                                             | yes                             |
| OpenCode Go    | local `GET /api/experimental/usage/limits` → `data.go.{rolling,weekly,monthly}.{percent,limited,resetsAt}`        | yes (source = the local server) |
| Kiro           | refresh-token `POST` then signed `GET`, credentials from AWS SSO cache / kiro-cli SQLite                          | no — needs a **command plugin** |
| Ollama Cloud   | Firefox `cookies.sqlite` copy + HTML regex                                                                        | no — needs a **command plugin** |

`GET /api/experimental/usage/limits` returned `data: null` here (no OpenCode
Go login); schema verified from the OpenAPI document.

## 4. OpenCode v2.6.7 building blocks for the guard

Verified against <https://opencode.ai/docs/openapi.json> and the live server.

| Need                     | Route                                      | Facts                                                                                                                                                                                                                                                                                     |
| ------------------------ | ------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Who is running           | `GET /api/session/active`                  | `{"data":{"ses_…":{"type":"running"}}}` — "sessions missing from the result are idle"                                                                                                                                                                                                     |
| Which provider           | `GET /api/session/{id}`                    | `model.providerID`, `parentID` (set = subagent), `title`, `location.directory`                                                                                                                                                                                                            |
| Alias → provider         | `GET /api/provider/{id}`                   | `data.canonical` (e.g. `zai-coding-sleev` → `zai-coding-plan`)                                                                                                                                                                                                                            |
| Credentials              | `GET /api/credential`                      | `data[].{integrationID, active, value}` — `value` holds the key; DB read stays the fallback when the server is down                                                                                                                                                                       |
| **Warn a running agent** | `POST /api/session/{id}/synthetic`         | body `{text, delivery?, resume?}` — "a message the model reads as user input but the user didn't type, such as a notification". `delivery: "steer"` lands mid-turn ("steering wakes session execution"); `queue` waits for the turn to end. `resume: false` never starts an idle session. |
| Hard stop                | `POST /api/session/{id}/interrupt`         | returns `{interrupted}`; `interrupted=false` means nothing was running. `?resume=true` continues with pending steer items.                                                                                                                                                                |
| Cancel a parked warning  | `DELETE /api/session/{id}/inbox/{inboxID}` | no-op once delivered                                                                                                                                                                                                                                                                      |
| Wait for idle            | `POST /api/experimental/session/{id}/wait` | long-poll until the agent stops                                                                                                                                                                                                                                                           |

So the warning does not have to interrupt: a steered synthetic message is
read at the next step boundary, which is exactly "stop development at 97 %"
without killing the turn. `POST /prompt` would also queue, but it is typed
`user` and starts the agent — the wrong tool for a notice.

## 5. Architecture

### 5.1 One model, one contract

Everything a source produces is a `QuotaSnapshot`; it is also the JSON that
`mdrv-oc quota status --json` prints and what a command plugin must output:

```json
{
	"schema": 1,
	"provider": "zai-coding-plan",
	"label": "GLM",
	"plan": "lite",
	"level": "ok",
	"windows": [
		{
			"name": "5h",
			"used_pct": 7.0,
			"used": null,
			"limit": null,
			"unit": null,
			"resets_at_ms": 1798616886541,
			"primary": true
		}
	],
	"fetched_at_ms": 1798600000000,
	"stale": false,
	"error": null
}
```

`level` is `ok | warn | stop | unknown`, evaluated against the guard
thresholds. A failed fetch keeps the last good `windows`, sets `error`, and
marks `stale` after 2 × interval (the Herdr semantics).

### 5.2 Sources — two kinds, one output

- **Spec** (declarative, data): endpoint + auth + credentials + extraction
  rules in JSONC. Ships compiled-in for the built-ins
  (`src/quota/builtins/*.jsonc` via `include_str!`, one `const` entry per
  file), and user files are loaded from
  `$XDG_CONFIG_HOME/mdrv-oc/quota.d/*.jsonc`. Adding a JSON provider = adding
  a file; zero Rust.
- **Command** (code, any language): a process that prints the contract above.
  For everything a spec cannot express (Kiro's token dance, Ollama's cookie
  scrape, HTML pages). Configured as
  `"kiro": {"command": ["bun", "~/quota-plugins/kiro.ts"]}`.

Rejected: in-process scripting (Rhai/Lua) and WASM — both add megabytes or a
runtime to a binary that is deliberately 7 MB and dependency-light.

### 5.3 Spec schema

```jsonc
{
	"id": "zai-coding-plan", // unique; equals an opencode provider id or its canonical
	"label": "GLM",
	"aliases": ["zhipuai-coding-plan"], // optional extra provider ids
	"interval_secs": 60, // minimum seconds between fetches
	"request": {
		"url": "https://api.z.ai/api/monitor/usage/quota/limit",
		"method": "GET",
		"headers": {},
		"timeout_secs": 20,
	},
	"auth": { "header": "Authorization", "format": "{key}" }, // "Bearer {key}", "token {key}", "x-api-key" …
	"credentials": [ // first one that yields a key wins
		{ "opencode": "zai-coding-plan" },
		{ "env": "ZAI_API_KEY" },
		{ "command": ["pass", "show", "ai/zai"] },
	],
	"success": { "path": "code", "equals": 200 }, // optional; false → error
	"error_message": "msg", // optional path
	"exhausted": [ // optional; match → level "stop"
		{ "http_status": [402, 429] },
		{ "path": "error.code", "equals": "insufficient_coins" },
	],
	"plan": { "path": "data.level" },
	"windows": [
		{
			"name": "5h",
			"base": { "path": "data.limits", "where": { "type": "TOKENS_LIMIT" } },
			"used_pct": "percentage",
			"resets_at": { "path": "nextResetTime", "unit": "ms" }, // ms | s | iso8601
			"primary": true,
		},
		{
			"name": "5h",
			"base": {
				"path": "data.limits",
				"where": { "type": "CREDIT_LIMIT", "unit": 3 },
			},
			"used_pct": "percentage",
			"used": "currentValue",
			"limit": "usage",
			"unit": "credits",
			"resets_at": { "path": "nextResetTime", "unit": "ms" },
			"primary": true,
		},
		{
			"name": "7d",
			"base": {
				"path": "data.limits",
				"where": { "type": "CREDIT_LIMIT", "unit": 6 },
			},
			"used_pct": "percentage",
			"used": "currentValue",
			"limit": "usage",
			"unit": "credits",
			"resets_at": { "path": "nextResetTime", "unit": "ms" },
		},
	],
}
```

Rules:

- **Path** = dot-separated keys, numeric segment = array index
  (`quota_snapshots.premium_interactions.percent_remaining`).
  `base.where` is field equality and selects the **first** matching element
  of an array. A window whose paths do not resolve is skipped; no window at
  all is an error ("no data"), so a plan change degrades to a message, not a
  crash.
- **`used_pct`** is a path _or_ arithmetic when the API reports remainders:
  `{ "expr": "100 * (1 - remaining / plan)", "vars": { "remaining": "balance.remaining", "plan": { "const": 1000 } } }`
  — `+ - * / ( )` over numbers, nothing more. Zaleris will need this.
- Same name in several windows = alternatives (Z.AI `TOKENS_LIMIT` _or_
  `CREDIT_LIMIT`); the first that resolves wins, the other is dropped.
- OpenKodo is three windows with no `base`: `"used_pct": "window_5h_used_pct"`,
  `"resets_at": {"path": "resets_5h_at", "unit": "iso8601"}`, and so on.
- JSONC (comments allowed) is parsed with a ~40-line comment stripper on top
  of `serde_json` — no new dependency, same style as `opencode.jsonc`.

### 5.4 Credentials

Order per spec: OpenCode store (server `GET /api/credential` when the
service runs, else read-only `opencode.db` with the `integration_id` /
`connector_id` + NULL-`active` rules), then env, then a command (password
managers). The key is never printed, logged or templated; the snapshot
records only its _origin_ (`opencode`, `env:NAME`, `command`).

### 5.5 Snapshot store

`$XDG_STATE_HOME/mdrv-oc/quota.json` (one object per provider), written
atomically behind the daemon lock; a `flock` on
`quota.lock` serializes `check` against the daemon. Pure reads (`status
--offline`) never lock.

### 5.6 Text design

Named templates, overridable in `$XDG_CONFIG_HOME/mdrv-oc/quota.jsonc`, plus
`--template '<inline>'` for one-offs:

| name     | default                                                                                                                                                                                                                                                                                                                       | used by                                         |
| -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------- |
| `line`   | `{label} {status} · ⏰ {reset} · {ago}{stale}`                                                                                                                                                                                                                                                                                | Herdr tab bar, statuslines, `console.nu` footer |
| `detail` | `{label} · {plan}` / bar / one row per window / `Resets {reset_in} · checked {ago}{stale}`                                                                                                                                                                                                                                    | `quota check` / `status`                        |
| `warn`   | `[mdrv-oc quota guard] {label} quota is at {pct}% ({window} window, resets {reset_in}). Stop starting new work now: finish the step you are on, leave nothing half-edited (commit or stash), write a short handoff note (done / remaining / where to look) and end your turn. Do not start new tasks until the quota resets.` | the steered synthetic message                   |
| `stop`   | `[mdrv-oc quota guard] {label} quota exhausted ({pct}%). Interrupting this session; resume after {reset_in}.`                                                                                                                                                                                                                 | sent right before `interrupt`                   |

Placeholders: `{id}` `{label}` `{plan}` `{level}`; `{pct}` (primary window,
max of windows for the guard), `{pct:5h}` per window, `{used:5h}` `{limit:5h}`
`{unit:5h}`; `{bar}` / `{bar:20}`; `{reset}` (local clock) `{reset_in}`
(`3h12m`) `{reset_date}` (`Dec 7 10:02`) with `:window`; `{ago}`; `{stale}`
(` !` when stale); `{error}`; `{status}` = `42%` | `✖ <error>` | `…` (the
Herdr rules); `{windows}` = the pre-rendered rows. Filter `|plain` strips
colour; otherwise colour follows `{level}` and is emitted only on a TTY.
No conditionals in v1 — `{status}`/`{stale}`/`{error}` cover the real cases.

### 5.7 Quota guard

Runs on every daemon tick (20 s) when quota is configured; `quota watch`
runs the same loop alone.

1. Refresh sources whose snapshot is older than `interval_secs`.
2. `level`: `stop` when any window ≥ `stop_pct` (100) or an `exhausted` rule
   matched; else `warn` when ≥ `warn_pct` (97); else `ok`.
3. On `warn`/`stop`: `GET /api/session/active` → for each session
   `model.providerID` → spec (id, alias, then server `canonical`). Sessions on
   providers without a source are ignored.
4. `warn` → `POST /synthetic {text: warn, delivery: "steer"}` once per
   **session per window** (key = session id + `resets_at_ms`); re-arms when
   the window resets. `subagents: warn | interrupt | ignore` decides what
   happens to sessions with a `parentID`.
5. `stop` → `interrupt` sessions that were warned at least
   `interrupt_after_minutes` ago (0 = at once). Optional
   `hold_scheduled: true` keeps scheduled prompt jobs for that provider
   `pending` instead of burning a retry against a dead quota.
6. Log line per action on the daemon's stderr; optional `notify_command`
   template for a desktop notification.

Daemon change: `tick_once` currently returns as soon as no job is due — the
guard runs before that early return.

### 5.8 CLI

```
mdrv-oc quota check   [PROVIDER…] [--refresh] [--format line|detail|json] [--template T] [--json|--pretty]
mdrv-oc quota status  [PROVIDER…] [--offline] [--max-age SECS] [--format …]   # snapshot; refreshes only when stale
mdrv-oc quota list                 # sources found, credential origin, enabled, interval
mdrv-oc quota test    SPEC         [--fixture RESPONSE.json]                  # parser against a saved body, no network
mdrv-oc quota watch   [--once] [--interval SECS]
mdrv-oc daemon                     # prompt scheduler + guard
```

Herdr becomes one config line — `tab_bar_right = [{ type = "command",
command = "mdrv-oc quota status --format line", interval_seconds = 30,
timeout_seconds = 25 }]` — and `console.nu` gets the same string in its
footer. `specs/mdrv-oc.yaml` gains the `quota` subtree.

### 5.9 Code layout — no new dependencies

```
src/quota/mod.rs       re-exports
src/quota/spec.rs      schema, JSONC loader, built-in specs        (src/quota/builtins/*.jsonc)
src/quota/path.rs      path + where + arithmetic expressions
src/quota/credential.rs
src/quota/snapshot.rs  model, store, atomic write, staleness
src/quota/source.rs    spec fetch (ureq) + command plugin runner
src/quota/format.rs    templates
src/quota/guard.rs     levels, session mapping, steer/interrupt, dedupe
src/http.rs            tiny request helper shared with server.rs (method/url/headers/timeout)
src/commands/quota.rs  clap handlers
```

Estimated +150–250 KB on the release binary; MSRV unchanged.

## 6. Where Bun 1.5 and TypeScript 7.1 fit

- Command plugins can be plain TypeScript run by `bun` — no compile step,
  same as `oc-quota` today. `bun check` (no `typescript` package needed),
  `bun lint`, `bun fmt` and `bun test` replace `tsc`, `dprint` and the
  current absence of tests in `oc-quota`.
- `bun compile` makes a plugin a standalone executable for machines without
  Bun (≈19 MB with `--trim`, 0.6 MB with `--no-compile-runtime` sharing one
  runtime) — optional, per plugin.
- The engine itself stays in Rust: the binary, MSRV and zero-runtime rules
  of `mdrv-oc` are not worth a JS dependency.

## 7. What happens to the three repos

| Repo             | Fate                                                                                                                                                                                                              |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `herdr-oc-quota` | Retired into the Herdr config line above; its store, staleness and one-line renderer live on in `src/quota/`. Keep for history.                                                                                   |
| `oc-quota`       | TUI toast stays an OpenCode plugin but reads `mdrv-oc quota status --json` instead of fetching. zai/copilot/kimi/neuralwatt become specs; kiro/ollama become Bun command plugins with real tests.                 |
| `mdrv-oq`        | Stays the GUI. Desktop: depend on `mdrv_oc::quota` (path/git dep) instead of its own Z.AI code, or shell out to `quota status --json`. Android service can keep calling the endpoint through the same spec later. |

## 8. Delivery plan

1. **Core + CLI** — model, JSONC config, spec engine, credentials, store,
   templates, `check/status/list/test`, built-ins zai (+ the real response
   above as fixture), openkodo, zaleris (provisional until `/v1/balance` is
   captured), copilot/kimi/neuralwatt ported as specs. Unit tests per spec
   with recorded bodies, parser edge cases (missing window, error envelope,
   `where` fallback).
2. **Guard** — daemon integration, session mapping, steer/interrupt, dedupe,
   scheduled-job hold; tests against a `std::net::TcpListener` mock of the
   OpenCode API. One manual end-to-end run on a throwaway session to confirm
   a steered synthetic message is read mid-turn.
3. **Plugins + migrations** — command runner + contract docs, kiro/ollama
   plugins, Herdr config switch, `console.nu` footer, completion spec,
   README, version bump.

## 9. Decisions needed

1. **Zaleris**: a `/v1/balance` response (or the key on this machine).
2. **Config format**: JSONC (zero dependency, like `opencode.jsonc`) vs TOML
   (`toml` crate, larger binary).
3. **Guard defaults**: warn at 97 %, interrupt at 100 %; interrupt a warned
   session immediately or after N minutes; subagents warned, interrupted or
   ignored.
4. **Command plugins**: run through `bun` from PATH (default) or require
   `bun compile` binaries.
5. **Deps**: `cargo update` now; `ureq` kept on `ring` (see §10).

## 10. Dependencies (done alongside this proposal)

`rusqlite` 0.41 → 0.44, `jiff` 0.2 → 1.1, `ureq` 3.5 → 3.6, `clap` 4.6.10,
`anyhow` 1.0.105, `serde` 1.0.230, `serde_json` 1.0.157, `zstd` 0.14.6.
`ureq ≥ 3.6` switches its default TLS feature to aws-lc-rs (cmake + C
toolchain on every release target, bigger binary); `mdrv-oc` selects
`rustls-no-provider` + `rustls/ring` instead, so `ring` stays the provider.
