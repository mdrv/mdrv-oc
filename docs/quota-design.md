# Quota in `mdrv-oc` — research and design

Status: **design agreed 2026-12-30, not yet implemented**. Written after
reading `/g/oc-quota`, `/g/herdr-oc-quota`, `/g/mdrv-oq` in full and probing
the OpenCode v2.6.7 service and the three provider APIs from this machine.
Numbers and JSON below are copied from live responses unless marked otherwise.
Keys never appear here or in the repository.

## 1. Goal

1. `mdrv-oc` can check LLM quota for the providers this machine runs agents on
   (Z.AI first; new: Zaleris, OpenKodo; more later).
2. A provider integration is a **plugin / separate component** — adding one
   must not grow the core.
3. Endpoint, parser and the **text design** of what is shown are user
   definable.
4. **Quota guard**: warn _running_ agents to stop before the quota is gone
   (97 % used) instead of brute-forcing until requests fail, and interrupt
   them at 99 % — the provider already refuses at 100 %.

## 2. Decisions (2026-12-30)

| Topic                       | Decision                                                                                                                                      |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| Config + spec format        | **TOML**, edited through `toml_edit` so hand edits, `mdrv-oc config set`, the Nushell console and a GUI keep each other's comments and layout |
| Guard thresholds            | warn at **97 %**, interrupt **immediately at 99 %**                                                                                           |
| Command plugins             | run directly with **`bun` ≥ 1.5** from PATH — no `bun compile`                                                                                |
| `herdr-oc-quota`, `mdrv-oq` | no longer used, to be archived — nothing migrates from them                                                                                   |
| Dependencies                | updated 2026-12-30 (`63c8c51`); `ureq` kept on `ring`                                                                                         |

Defaults I picked where no decision was asked for — changeable in config:
`subagents = "warn"`, `hold_scheduled = true`, guard **opt-in**
(`quota.guard.enabled`, see §5.7), config path `~/.config/mdrv-oc/config.toml`.

## 3. What existed before

|           | `oc-quota`                                           | `herdr-oc-quota` (archived)    | `mdrv-oq` (archived)                 |
| --------- | ---------------------------------------------------- | ------------------------------ | ------------------------------------ |
| Stack     | TypeScript on Bun, no build (`quota.ts` 1 109 lines) | Rust, single file (634 lines)  | NSH app, Rust core + Android service |
| Providers | 6: zai, copilot, kimi, neuralwatt, kiro, ollama      | 1: Z.AI                        | 1: Z.AI                              |
| Surface   | OpenCode TUI toast on turn end + CLI                 | Herdr tab-bar segment          | tray + dashboard + Android           |
| Tests     | none (`tsc --noEmit` only)                           | shell suite with a mock server | ~38 unit tests, not in CI            |

The same Z.AI logic existed three times with three variants of the credential
SQL. `oc-quota` fuses fetch + parse + format (`makeRequestWithProvider`
returns rendered strings) and asserts `find(...)!` on `TOKENS_LIMIT`, which
throws the moment a plan returns a different limit type. Every provider is an
`if` branch; nothing is pluggable.

Ideas kept: the credential lookup rules (v2 DB `integration_id` / legacy
`connector_id`, `active = NULL` treated as active), the snapshot store
(atomic tmp + rename, `flock`, stale = 2 × interval), the one-line renderer,
the once-per-reset-cycle alert re-arm.

## 4. Providers

### Z.AI (`zai-coding-plan`; alias `zai-coding-sleev` → `canonical: zai-coding-plan`)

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

- `percentage` is **used** percent; `nextResetTime` is epoch **ms**.
- `TOKENS_LIMIT` `unit:3, number:5` = the 5-hour window. `TIME_LIMIT` is a
  tool quota (search / web-reader / zread) — not the dev quota.
- Other plans return `CREDIT_LIMIT` entries instead: `unit:3` = 5-hour,
  `unit:6` = weekly, with `currentValue` / `usage` / `remaining`
  (`ausum197/zai-usage` SKILL.md). The spec therefore selects **by `type`
  and `unit`**, never "first entry".
- Errors: HTTP 200 with `data` missing and `msg` set (`{"code":N,"msg":…}`).
- Key: OpenCode credential store (`zai-coding-plan`, `active = NULL` here),
  else `ZAI_API_KEY`, else `ZHIPU_API_KEY`.

### Zaleris (`zaleris`) — <https://ai.zaleris.com/docs>, probed 2026-12-30

`GET https://ai.zaleris.com/v1/balance`, `Authorization: Bearer zl_…` → 200:

```json
{
	"account_id": 18312,
	"tier": "ultra",
	"tier_label": "Ultra",
	"plan_period_key": "2026-12-30",
	"plan_daily_micro": 6000000000,
	"plan_used_micro": 0,
	"plan_remaining_micro": 6000000000,
	"exchanged_balance_micro": 0,
	"total_available_micro": 6000000000,
	"plan_daily": "6000",
	"plan_used": "0",
	"plan_remaining": "6000",
	"exchanged_balance": "0",
	"total_available": "6000",
	"rpm_limit": 30,
	"concurrency_limit": 16,
	"resets_at": "2026-12-31T00:00:00+00:00",
	"alt_suspended": false
}
```

- `*_micro` are integers (1 coin = 10⁶ micro) — exact math; the `plan_*`
  string fields duplicate them.
- `resets_at` is ISO 8601 **with a numeric offset** (`+00:00`), not `Z`.
- Requests draw from daily plan coins first, then from **exchanged coins,
  which never expire**; `total_available_micro` is the real headroom. The
  spec computes used % over `plan_daily + exchanged` so the guard only stops
  when requests would really fail (identical to the plan % while
  `exchanged = 0`).
- Errors: `401 {"error":{"code":"invalid_api_key","message":…}}`;
  `insufficient_coins` is a `429` with the same envelope. ~1 s per call.
- `GET /v1/usage` → `{"object":"list","data":[{model, endpoint, status,
  input_tokens, cached_tokens, output_tokens, coins, coins_micro, latency_ms,
  created_at, …}]}` — enough for a burn-rate / "quota gone in N minutes"
  estimate later (§9).
- In `opencode.jsonc` the provider is
  `providers.zaleris.settings.{baseURL, apiKey}` with
  `package = "aisdk:@ai-sdk/openai-compatible"`. **That key is not in the
  credential store** (`GET /api/credential` lists only zai + nvidia) — see
  §5.4.

### OpenKodo (`openkodo`) — <https://openkodo.ai/docs/api>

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
	"period_end": "2026-12-30T10:02:22Z"
}
```

All `*_used_pct` are 0–100 used. Cached 10 s server-side; **60 requests/min**,
above that `429` + `Retry-After`. Unknown fields must be ignored. `402` =
credit exhausted. **Verified live on a Lite Annual plan (2026-12-31)**, and
cross-checked against the official `ok` CLI (`/tmp/openkodo-cli`), which
calls the same endpoint and reads the same fields. The three dashboard
meters map as: 5-hour → `window_5h_used_pct` (resets `resets_5h_at`),
Weekly → `window_7d_used_pct` (resets `resets_7d_at`), Monthly →
`plan_used_pct` (also `credits_included_micros - credits_remaining_micros`
over `credits_included_micros`). **The monthly reset is not exposed to API
keys**: `period_end` is the term end on an Annual plan (2027-12-31), not
the next monthly reset the dashboard shows; the dashboard's real reset
comes from `/api/user/overview`, which only accepts a browser session
(`/api/user/usage?days=30` and `/api/user/overview` return 401 with the API
key). So the `monthly` window carries the share and no claimed reset.
`model_windows` is an estimate of per-model 5h counts (empty until traffic).

### Already written in `oc-quota`, portable as specs / plugins

| Provider       | Request                                                                                                           | Declarative spec?   |
| -------------- | ----------------------------------------------------------------------------------------------------------------- | ------------------- |
| GitHub Copilot | `GET api.github.com/copilot_internal/user`, `Authorization: token <key>` → `quota_snapshots.premium_interactions` | yes                 |
| Kimi           | `GET api.kimi.com/coding/v1/usages`, Bearer → `usage` + `limits[]` (weekly + minute window)                       | yes (two windows)   |
| Neuralwatt     | `GET api.neuralwatt.com/v1/quota`, Bearer → `balance`, `subscription`                                             | yes                 |
| OpenCode Go    | local `GET /api/experimental/usage/limits` → `data.go.{rolling,weekly,monthly}.{percent,limited,resetsAt}`        | yes                 |
| Kiro           | refresh-token `POST`, then a signed `GET`; credentials from AWS SSO cache / kiro-cli SQLite                       | no — command plugin |
| Ollama Cloud   | Firefox `cookies.sqlite` copy + HTML regex                                                                        | no — command plugin |

`GET /api/experimental/usage/limits` returned `data: null` here (no OpenCode
Go login); schema verified from the OpenAPI document.

## 5. OpenCode v2.6.7 building blocks for the guard

Verified against <https://opencode.ai/docs/openapi.json>, the config schema
at <https://opencode.ai/config.json> and the live server.

| Need                     | Route                                      | Facts                                                                                                                                                                                                                                                                                     |
| ------------------------ | ------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Who is running           | `GET /api/session/active`                  | `{"data":{"ses_…":{"type":"running"}}}` — "sessions missing from the result are idle"                                                                                                                                                                                                     |
| Which provider           | `GET /api/session/{id}`                    | `model.providerID`, `parentID` (set = subagent), `title`, `location.directory`                                                                                                                                                                                                            |
| Alias → provider         | `GET /api/provider/{id}`                   | `data.canonical` (e.g. `zai-coding-sleev` → `zai-coding-plan`); `data.settings` carries the `opencode.jsonc` settings incl. `apiKey` for file-configured providers                                                                                                                        |
| Credential store         | `GET /api/credential`                      | `data[].{integrationID, active, value}` — only providers whose key went through OpenCode's own login                                                                                                                                                                                      |
| Config file              | `~/.config/opencode/opencode.jsonc`        | `providers.<id>.settings.apiKey` (current form); `provider.<id>.options.apiKey` is the deprecated form. `providers` hot-reloads: `zaleris` appeared in `GET /api/provider` right after the edit                                                                                           |
| **Warn a running agent** | `POST /api/session/{id}/synthetic`         | body `{text, delivery?, resume?}` — "a message the model reads as user input but the user didn't type, such as a notification". `delivery: "steer"` lands mid-turn ("steering wakes session execution"); `queue` waits for the turn to end. `resume: false` never starts an idle session. |
| Hard stop                | `POST /api/session/{id}/interrupt`         | returns `{interrupted}`; `false` = nothing was running. `?resume=true` continues with pending steer items.                                                                                                                                                                                |
| Cancel a parked warning  | `DELETE /api/session/{id}/inbox/{inboxID}` | no-op once delivered                                                                                                                                                                                                                                                                      |
| Wait for idle            | `POST /api/experimental/session/{id}/wait` | long-poll until the agent stops                                                                                                                                                                                                                                                           |

So the warning does not have to interrupt: a steered synthetic message is
read at the next step boundary — "stop development at 97 %" without killing
the turn. `POST /prompt` is typed `user` and starts the agent — the wrong
tool for a notice.

## 6. Architecture

### 6.1 One model, one contract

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
marks `stale` after 2 × interval.

### 6.2 Sources — two kinds, one output

- **Spec** (declarative, data): endpoint + auth + credentials + extraction
  rules in TOML. Ships compiled-in for the built-ins
  (`src/quota/builtins/*.toml` via `include_str!`), user files are loaded
  from `~/.config/mdrv-oc/quota.d/*.toml`. Adding a JSON provider = adding a
  file; zero Rust.
- **Command** (code, any language): a process that prints the contract
  above, e.g. `command = ["bun", "~/quota-plugins/kiro.ts"]`. For everything
  a spec cannot express (Kiro's token dance, Ollama's cookie scrape, HTML
  pages).

Rejected: in-process scripting (Rhai/Lua) and WASM — both add megabytes or a
runtime to a binary that is deliberately small and dependency-light.

### 6.3 Spec schema (TOML)

Z.AI, the richest one:

```toml
id = "zai-coding-plan" # unique; an opencode provider id or its canonical
label = "GLM"
aliases = ["zhipuai-coding-plan"] # extra provider ids that map here
interval_secs = 60 # minimum seconds between fetches

[request]
url = "https://api.z.ai/api/monitor/usage/quota/limit"
# method = "GET" (default), headers = { … }, timeout_secs = 20

[auth]
header = "Authorization"
format = "{key}" # raw key — no Bearer; others use "Bearer {key}", "token {key}"

[[credentials]] # first one that yields a key wins
opencode = "zai-coding-plan"
[[credentials]]
env = "ZAI_API_KEY"
[[credentials]]
env = "ZHIPU_API_KEY"
# [[credentials]] command = ["pass", "show", "ai/zai"]

success = { path = "code", equals = 200 } # optional; false → error
error_message = "msg"
plan = { path = "data.level" }

[[windows]]
name = "5h"
base = { path = "data.limits", where = { type = "TOKENS_LIMIT" } }
used_pct = "percentage"
resets_at = { path = "nextResetTime", unit = "ms" } # ms | s | iso8601
primary = true

[[windows]]
name = "5h"
base = { path = "data.limits", where = { type = "CREDIT_LIMIT", unit = 3 } }
used_pct = "percentage"
used = "currentValue"
limit = "usage"
unit = "credits"
resets_at = { path = "nextResetTime", unit = "ms" }
primary = true

[[windows]]
name = "7d"
base = { path = "data.limits", where = { type = "CREDIT_LIMIT", unit = 6 } }
used_pct = "percentage"
used = "currentValue"
limit = "usage"
unit = "credits"
resets_at = { path = "nextResetTime", unit = "ms" }
```

Zaleris — arithmetic over remainders, and a stop rule that is not a
percentage:

```toml
id = "zaleris"
label = "Zaleris"

[request]
url = "https://ai.zaleris.com/v1/balance"
[auth]
header = "Authorization"
format = "Bearer {key}"
[[credentials]]
opencode = "zaleris"
[[credentials]]
env = "ZALERIS_API_KEY"

error_message = "error.message"
plan = { path = "tier_label" }

[[windows]]
name = "daily"
used = "plan_used_micro"
limit = "plan_daily_micro"
scale = 0.000001 # display divisor: micro-coins → coins
unit = "coins"
used_pct = { expr = "100 * (1 - total / (plan + exchanged))" } # exchanged coins never expire
vars = { total = "total_available_micro", plan = "plan_daily_micro", exchanged = "exchanged_balance_micro" }
resets_at = { path = "resets_at", unit = "iso8601" }
primary = true

[[exhausted]]
path = "error.code"
equals = "insufficient_coins"
```

OpenKodo — flat fields, three windows, no `base`:

```toml
id = "openkodo"
label = "Kodo"
[request]
url = "https://api.openkodo.ai/api/plugin/usage"
[auth]
header = "Authorization"
format = "Bearer {key}"
[[credentials]]
opencode = "openkodo"
[[credentials]]
env = "OPENKODO_API_KEY"
plan = { path = "plan" }
[[windows]]
name = "5h"
used_pct = "window_5h_used_pct"
resets_at = { path = "resets_5h_at", unit = "iso8601" }
primary = true
[[windows]]
name = "7d"
used_pct = "window_7d_used_pct"
resets_at = { path = "resets_7d_at", unit = "iso8601" }
[[windows]]
name = "monthly"
used_pct = "plan_used_pct"
[[exhausted]]
http_status = 402
```

Rules:

- **Path** = dot-separated keys, numeric segment = array index
  (`quota_snapshots.premium_interactions.percent_remaining`).
  `base.where` is field equality and selects the **first** matching element
  of an array. A window whose paths do not resolve is skipped; no window at
  all is an error ("no data"), so a plan change degrades to a message, not a
  crash.
- **`used_pct`** is a path, or `{ expr, vars }` — `+ - * / ( )` over numbers,
  nothing more. Inside `expr`, `used` and `limit` refer to the window's own
  fields; `vars` maps names to paths or `{ const = N }`.
- Same `name` in several windows = alternatives (Z.AI `TOKENS_LIMIT` _or_
  `CREDIT_LIMIT`); the first that resolves wins, the others are dropped.
- `[[exhausted]]` rules force `level = "stop"`: `http_status = N` or
  `path`/`equals`. `scale` only affects display.

### 6.4 Credentials

The `opencode = "<provider id>"` entry resolves, in order:

1. running server `GET /api/provider/{id}` → `data.settings.apiKey`
   (file-configured providers such as `zaleris`), then
   `GET /api/credential` (`integrationID == id`, `active != false`);
2. on disk when the server is down: `~/.config/opencode/opencode.jsonc`
   (`providers.<id>.settings.apiKey`, deprecated
   `provider.<id>.options.apiKey`; comment-tolerant), then the `credential`
   table of `opencode.db` (`integration_id` / legacy `connector_id`,
   `active IS NULL OR active != 0`, newest first);
3. env vars named in that provider's `env` list.

Then the remaining `[[credentials]]` entries (`env`, `command`). The key is
never printed, logged or templated; the snapshot records only its _origin_
(`opencode`, `env:NAME`, `command`).

### 6.5 Config, snapshot store

`~/.config/mdrv-oc/config.toml` — mdrv-oc's first config file; everything in
it has a default, so the file is optional:

```toml
[quota]
interval_secs = 60 # default minimum seconds between fetches
warn_pct = 97 # warn threshold, percent used
stop_pct = 99 # stop (interrupt) threshold, percent used

[quota.format] # text design — see §6.6; omitted names fall back to the built-ins
line = "{label} {mark}{pct}{reset_in}{stale}{error}"

[quota.providers.zai-coding-plan] # per-provider overrides
warn_pct = 90 # e.g. warn earlier on this one
stop_pct = 97 # and interrupt earlier too
interval_secs = 120
enabled = false # turn a source off without deleting it

[quota.commands.kiro] # command plugin: prints one snapshot as JSON on stdout
command = [
	"bun",
	"run",
	"~/quota-plugins/kiro.ts",
] # bun ≥ 1.5 directly, no compile step
label = "Kiro"
interval_secs = 300
```

`mdrv-oc config path | get KEY | set KEY VALUE | unset KEY` edit it through
`toml_edit`, which preserves comments, key order and formatting, so a GUI or
the Nushell console can edit the same file afterwards. `set` re-validates the
whole document, so an unknown key or a bad value is rejected before writing.

**Shipped note (Phase 1, 2026-12-30):** the guard keys moved up — thresholds
live in `[quota]` (global) and `[quota.providers.<id>]` (per provider); there
is no `[quota.guard]` table yet and the guard itself is Phase 2. Command
plugins are `[quota.commands.<id>]` (not `[quota.sources.*]`), and a plugin's
`provider`/`label`/`level` may be omitted — the entry names them and
mdrv-oc recomputes the level.

Snapshots: `~/.local/state/mdrv-oc/quota.json` (one object per provider),
written atomically behind the daemon lock; `quota.lock` serializes `check`
against the daemon. Pure reads (`status --offline`) never lock.

### 6.6 Text design

Named templates in `[quota.format]`, plus `--template '<inline>'` for
one-offs:

| name     | default                                                                                                                                                                                                                                                                                                                       | used by                             |
| -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------- |
| `line`   | `{label} {status} · ⏰ {reset} · {ago}{stale}`                                                                                                                                                                                                                                                                                | statuslines, `console.nu` footer    |
| `detail` | `{label} · {plan}` / bar / one row per window / `Resets {reset_in} · checked {ago}{stale}`                                                                                                                                                                                                                                    | `quota check` / `status`            |
| `warn`   | `[mdrv-oc quota guard] {label} quota is at {pct}% ({window} window, resets {reset_in}). Stop starting new work now: finish the step you are on, leave nothing half-edited (commit or stash), write a short handoff note (done / remaining / where to look) and end your turn. Do not start new tasks until the quota resets.` | the steered synthetic message       |
| `stop`   | `[mdrv-oc quota guard] {label} quota exhausted ({pct}%). This session was interrupted; resume after {reset_in}.`                                                                                                                                                                                                              | queued into the interrupted session |

Placeholders: `{id}` `{label}` `{plan}` `{level}`; `{pct}` (primary window;
the guard uses the max over windows), `{pct:5h}` per window, `{used:5h}`
`{limit:5h}` `{unit:5h}`; `{bar}` / `{bar:20}`; `{reset}` (local clock)
`{reset_in}` (`3h12m`) `{reset_date}` (`Dec 7 10:02`) with `:window`;
`{ago}`; `{stale}` (` !` when stale); `{error}`; `{status}` = `42%` |
`✖ <error>` | `…`; `{windows}` = the pre-rendered rows. Filter `|plain`
strips colour; otherwise colour follows `{level}` and is emitted only on a
TTY. No conditionals in v1 — `{status}`/`{stale}`/`{error}` cover the real
cases.

### 6.7 Quota guard _(shipped 2026-12-30)_

Runs on every daemon tick (20 s) when `quota.guard.enabled` (default on);
`quota watch` was dropped — the guard in the daemon supersedes it.

1. Refresh sources whose snapshot is older than their interval
   (`refresh_stale`: `now - max(fetched_at_ms, error_at_ms) >= interval`,
   so an erroring source retries at its own cadence, not every tick).
2. The stored snapshot's `level` is used as-is: `stop` when the primary
   window ≥ `stop_pct` or an `exhausted` rule matched; `warn` when ≥
   `warn_pct`; stale readings do not act.
3. `GET /api/session/active` → for every listed session `model.providerID`
   → the server's `canonical` id (unknown provider → itself) → the snapshot
   with that provider id. Sessions whose provider has no snapshot are
   ignored; idle sessions are never touched (a synthetic would start them).
4. `warn` (and, for subagents, `stop`) → `POST /api/session/{id}/synthetic`
   with the rendered `[quota.format] warn` text and `delivery: "steer"`,
   once per session + provider + window (`resets_at_ms` is part of the
   key), so a fresh window cycle warns again. A `warn` entry may be
   upgraded to a `stop` on the same window.
5. `stop` on a non-subagent → the stop text (steer) **and** `POST
   /api/session/{id}/interrupt`. (The planned two-step — queue an
   explanation for the next run — was dropped: one steered stop message
   reads the same way.)
6. `subagents` policy: `warn` (default — subagents get the warn text even
   at stop, never interrupted), `interrupt`, `ignore`.
7. Failed sends are not deduped — retried on the next tick. Dedupe state
   lives in `<state>/mdrv-oc/guard.json`, pruned after 7 days.
8. `hold_scheduled` (default on): a due job whose target provider is at
   stop (its `--model` override, else the target session's current model)
   is held — not claimed, no attempt counted — with `held_ms`/`held_reason`
   on the job, shown as `held: …` in `session prompt list`; the hold is
   re-announced only when the reason changes.
9. Routes (`[[quota.routes]]`, shipped the same day): when a rule's
   `from` provider matches the snapshot at the rule's `at` level
   (`warn` fires from warn_pct up, `stop` only at stop), the running
   session's model is switched to `model` = `PROVIDER/MODEL` via `POST
   /api/session/{id}/model`, once per session + provider + window
   (action `route` in guard.json; a routed cycle is never warned about
   the same window). The agent is told where it now runs via the
   `[quota.format] route` text — `{target}` holds the target model.
   A rule with `session = "ses_…"` or `title = "text"` is scoped to
   that session (id exact, title substring) and is tried before the
   global rules; a target whose provider already reads warn/stop is
   skipped (no reading counts as healthy), so chains are just more
   rules and a fully busy set falls through to the plain warning.
10. Resume (shipped the same day): when a provider reads `ok`, all its
    warn/stop history clears; a session with a `stop` entry gets one
    "quota is back" (`[quota.format] resume` or the built-in). With
    `quota.guard.resume_at_reset` (default on) a `stop` entry also
    resumes one second after its window's `resets_at_ms`, even without a
    fresh ok reading — unless the provider is _still_ at stop on another
    window. `quota.guard.resume_message` overrides the text. Every
    action appends to `<state>/mdrv-oc/guard.log` (512 KiB, rotates to
    `guard.log.1`), shown by `daemon status`.

One manual end-to-end run confirmed the hold: a `--new` job with a zaleris
model override stayed pending with the reason while the planted stop was
fresh, and the daemon announced `⏸ holding sch_… (Zaleris quota is
exhausted — held until it resets)`. (Two earlier smoke runs actually
delivered — once on a stale binary, once because the planted stop expired
after its 60 s interval and the guard correctly refreshed the real 0.1 %
reading.)

### 6.8 CLI

```
mdrv-oc quota check   [PROVIDER…] [--format NAME] [--template T] [--color auto|always|never]
mdrv-oc quota status  [PROVIDER…] [--offline] [--max-age SECS] [--format …]
mdrv-oc quota list
mdrv-oc quota test    --spec FILE [--fixture RESPONSE.json] [--http-status N]
mdrv-oc quota spec new ID --url URL [--label TEXT] [--force]   (added later)
mdrv-oc quota doctor  [SOURCE] [--fixture RESPONSE.json] [--http-status N]  (alias: quota spec doctor)
mdrv-oc config path | get KEY | set KEY VALUE | unset KEY
```

Shipped exactly like this in Phase 1. Exit code of `check`/`status`/`test`
follows the worst level: 0 ok, 3 warn, 4 stop, 5 unknown. `--json`/`--pretty`
print the snapshot contract. Dropped for now: `quota watch` (the guard in
the daemon supersedes it); `--refresh` folded into `status`'s staleness rule.
`check`/`status` take PROVIDERs by id, alias or unique prefix; completion via
`__complete providers`, editable keys via `__complete configkeys`.

`console.nu` got the `line` template in its footer (2026-12-30: a bottom
label fed by `quota status --offline --format line`, degraded to
`quota: unavailable, rc N` when the CLI fails — note the Nushell
`(exit …)`-quits-the-shell trap recorded in docs/nushell-console.md).
`specs/mdrv-oc.yaml` gained the `quota` and `config` subtrees.

The console is now embedded (2026-12-30, later the same day): `mdrv-oc tui`
runs `nu/console.nu` via `include_str!`, `tui extract` writes it out for
customizing, a copy at `<config>/mdrv-oc/console.nu` or `$MDRV_OC_CONSOLE`
replaces the embedded one, and runs export `$MDRV_OC_BIN` so the console's
actions call the binary that opened it.

### 6.9 Code layout

```
src/config.rs          config.toml: typed load + toml_edit-based get/set
src/quota/mod.rs       re-exports
src/quota/spec.rs      schema, built-in specs                (src/quota/builtins/*.toml)
src/quota/path.rs      path + where + arithmetic expressions
src/quota/credential.rs
src/quota/snapshot.rs  model, store, atomic write, staleness
src/quota/source.rs    spec fetch (ureq) + command plugin runner
src/quota/format.rs    templates
src/quota/guard.rs     levels, session mapping, steer/interrupt, dedupe
src/http.rs            tiny request helper shared with server.rs (method/url/headers/timeout)
src/commands/quota.rs  clap handlers
src/commands/config.rs
```

New dependency: `toml_edit` 0.25 (`serde` feature) — 8 packages in the
lock (`winnow`, `toml_parser`, `toml_writer`, `toml_datetime`, `indexmap`,
`serde_spanned`, `equivalent`), MSRV 1.85.

Binary size (release, `x86_64-unknown-linux-gnu`, stripped): after the deps
update 7 166 968 B → with Phase 1 9 070 712 B → with everything up to
v0.4.0 and the follow-ups **9 433 976 B**. `cargo bloat --crates` on that
build says where it is: 2.2 MiB of generic/monomorphised code it cannot
attribute, 1.4 MiB `mdrv_oc` itself (serde derive for every spec, config and
snapshot type), 617 KiB `std`, then the TLS stack (rustls 496 + ring 299 +
webpki 60 + ureq/ureq_proto 304 ≈ 1.2 MiB), `zstd_sys` 346, `clap_builder`
338, jiff 194, serde_json 118, and the whole toml_edit stack only ~170 KiB.
So the earlier follow-up ideas (drop `tls12`, drop toml_edit) were aiming at
the small parts. The profile was the lever — measured 2026-12-30:

| build                                        | bytes     | vs. before |
| -------------------------------------------- | --------- | ---------- |
| `opt-level 3`, default LTO (what shipped)    | 9 433 976 | —          |
| `lto = "fat"`, `codegen-units = 1`           | 8 462 952 | −10.3 %    |
| + `opt-level = "s"` (**now in Cargo.toml**)  | 5 584 744 | −40.8 %    |
| fat LTO + `panic = "abort"` (no opt-level s) | 8 065 768 | −14.5 %    |

mdrv-oc waits on HTTP and SQLite, never on its own arithmetic, so `"s"` costs
nothing felt; `panic` stays unwind (abort would buy ~7 % more and change
what a panicking daemon does). Dropping `tls12` from our `rustls` feature
list was measured too: 0 bytes, because ureq's own rustls features turn it
back on in the unified build.

11. **Burn rate and ETA** (2026-12-30, after v0.4.0). `Store.history` keeps
    every good reading of a primary window for 24 hours (cap 2000 per
    provider); `Store::burn` needs two readings of the _current_ cycle at
    least 5 minutes apart inside the last 30 minutes and reports
    used-percent per hour, `None` while idle or right after a reset. The
    merged snapshot carries `burn_pct_per_hour` and `eta_ms`; templates get
    `{rate}`, `{eta}`, `{burn}`. `[quota] warn_minutes` / `stop_minutes`
    (per provider too) turn the ETA into a level: fewer minutes left than
    `stop_minutes` stops, fewer than `warn_minutes` warns, the percent
    threshold still wins when it is stricter. `source::refresh`
    re-classifies good readings after the merge so the guard sees it.

## 7. Where Bun 1.5 and TypeScript 7.1 fit

- Command plugins are plain TypeScript run by `bun` — no compile step, same
  as `oc-quota` today. `bun check` (no `typescript` package needed), `bun
  lint`, `bun fmt` and `bun test` replace `tsc`, `dprint` and the current
  absence of tests.
- The engine itself stays in Rust: the binary, MSRV and zero-runtime rules
  of `mdrv-oc` are not worth a JS dependency.

## 8. What happens to the repos

| Repo             | Fate                                                                                                                                                                                      |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `herdr-oc-quota` | Archived — Herdr moved on, the plugin is no longer used.                                                                                                                                  |
| `mdrv-oq`        | Archived.                                                                                                                                                                                 |
| `oc-quota`       | To confirm: the toast stays an OpenCode plugin but reads `mdrv-oc quota status --json`; zai/copilot/kimi/neuralwatt become specs, kiro/ollama become Bun command plugins with real tests. |

## 9. Delivery plan

1. **Config + core + CLI** _(done 2026-12-30)_ — `config.toml` (`toml_edit`),
   model, spec engine, credentials, store, templates, `config` and
   `quota check/status/list/test`, built-ins zai + zaleris (both with the
   live responses above as fixtures) and openkodo (live Lite response).
   Unit tests per spec with recorded bodies and parser edge cases (missing
   window, error envelope, `where` fallback, division by zero). Deviations
   from this document: thresholds under `[quota]`/`[quota.providers.<id>]`,
   plugins under `[quota.commands.<id>]`, no `quota watch`. Not yet:
   copilot/kimi/neuralwatt ports from `oc-quota` (Phase 3 plugin material).
2. **Guard** _(done 2026-12-30)_ — daemon integration (Phase 0 of
   `tick_once`, before the job claim), session mapping via the server's
   canonical ids, steered warn at `warn_pct`, steer + interrupt at
   `stop_pct`, dedupe per session/provider/window in `guard.json`,
   scheduled-job hold (`held_ms`/`held_reason`, no attempt burned).
   `subagents` policy `warn|interrupt|ignore`, `hold_scheduled`,
   `enabled`. 9 tests against the `TcpListener` mock; one manual
   end-to-end hold verified (see 6.7). Deviations: no queued stop text
   (one steered stop message instead), no `notify_command`, no `quota
   watch`.
3. **Plugins + polish** — command runner + contract docs, kiro/ollama
   plugins, `console.nu` footer, completion spec, README, version bump.
   Optional afterwards: burn-rate / ETA windows from Zaleris `/v1/usage`
   ("quota gone in N minutes" at the current pace) as a second, earlier
   warning.

## 10. Dependencies (done, `63c8c51`)

`rusqlite` 0.41 → 0.44, `jiff` 0.2 → 1.1 (`Zoned` → `ZonedDateTime`,
`to_zoned` → `to_zoned_datetime`), `ureq` 3.5 → 3.6, `clap` 4.6.10,
`anyhow` 1.0.105, `serde` 1.0.230, `serde_json` 1.0.157, `zstd` 0.14.6.
`ureq ≥ 3.6` switches its default TLS feature to aws-lc-rs (cmake + C
toolchain on every release target, bigger binary); `mdrv-oc` selects
`rustls-no-provider` + `rustls/ring` instead. Same compiler, same target
(`x86_64-unknown-linux-gnu`): binary 7 712 376 → 7 166 968 B (−7.1 %),
release tarball 3 611 154 → 3 293 419 B.
