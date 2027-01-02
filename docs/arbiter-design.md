# Quota-aware model arbiter

Status: phase 1 is built (policy engine, daemon enforcement for OpenCode,
CLI). Pi integration is designed but not built yet; phase 2 (OpenCode plugin
for retry-driven failover) is next.

## Goal

Pick the best allowlisted model for the current time and quota, and make
OpenCode use it without manual `/model` switching. The arbiter is the single
source of truth; OpenCode and Pi are thin enforcement clients.

Non-goals for phase 1:

- No new provider specs beyond RouterPlus (Z.AI, Zaleris and OpenKodo already
  have built-in specs).
- No Pi extension yet; the `arbiter pick --json` contract is the hand-off.
- No automatic model selection inside a provider (for example GLM-5.4 for a
  hard task); flagship models are manual-only.

## Policy

Times are WIB (`Asia/Jakarta`, UTC+7). Provider peak windows:

- Z.AI peak: Mon–Fri 13:00–17:00 WIB (14:00–18:00 UTC+8). Off-peak is 50%
  credit rate.
- OpenKodo peak: Mon–Fri 08:00–11:00 and 13:00–17:00 WIB (01:00–04:00 and
  06:00–10:00 UTC). Weekends and Chinese public holidays are off-peak all day.
- RouterPlus: fixed per-model list price at every hour; no peak/off-peak.
- Zaleris: daily coins reset at 00:00 UTC = 07:00 WIB.

Agreed weekday order:

| WIB         | Z.AI     | OpenKodo | Order                                         |
| ----------- | -------- | -------- | --------------------------------------------- |
| 00:00–08:00 | off-peak | off-peak | Z.AI → Zaleris (<80%) → OpenKodo → RouterPlus |
| 08:00–11:00 | off-peak | peak     | Z.AI → Zaleris → RouterPlus → OpenKodo        |
| 11:00–13:00 | off-peak | off-peak | Z.AI → Zaleris → OpenKodo → RouterPlus        |
| 13:00–17:00 | peak     | peak     | Zaleris → RouterPlus → Z.AI → OpenKodo        |
| 17:00–24:00 | off-peak | off-peak | Z.AI → Zaleris (<80%) → OpenKodo → RouterPlus |

The night window (00:00–08:00) continues the evening before it: Z.AI first
while it is healthy, Zaleris only up to 80% (the spend-down cap), then
OpenKodo and RouterPlus. Weekends use the off-peak order all day, with the
Zaleris cap in the evening. The exact thresholds are configuration, not code.

## Configuration

Everything lives in `[arbiter]` of `mdrv-oc`'s config
(`~/.config/mdrv-oc/config.toml`). This is the full example the tests and the
smoke runs use:

```toml
[arbiter]
enabled = true
timezone = "Asia/Jakarta"
manual_cooldown_secs = 1800 # a manual /model choice is respected this long
min_stay_secs = 600 # do not flap between healthy providers
resume_pct = 80 # a provider held out comes back below this
default_max_pct = 95 # for every window without its own max_pct
min_eta_minutes = 10 # not a target when the primary window runs dry sooner
probe_interval_secs = 300 # prove a held-down provider is back with a real request
agents = ["build", "plan"] # whose default model new sessions inherit

[arbiter.providers.zai-coding-plan]
switch_provider = "zai-coding-sleev" # OpenCode provider id used for switching
models = [
	{ id = "glm-5.3-flash", tier = "default" },
	{ id = "glm-5.4", tier = "flagship" }, # manual-only
]
[arbiter.providers.zai-coding-plan.windows.5h]
max_pct = 95
[arbiter.providers.zai-coding-plan.windows.7d]
max_pct = 95
[arbiter.providers.zai-coding-plan.burn]
window = "5h" # use this window down before it resets…
hours = 1 # …while it resets within this many hours
used_max_pct = 90 # …and it is under this much used when the burn starts

[arbiter.providers.zaleris]
models = [{ id = "deepseek-v4.1-flash-1214" }]
[arbiter.providers.zaleris.windows.daily]
max_pct = 95
[arbiter.providers.zaleris.burn]
window = "daily"
hours = 12
used_max_pct = 80
[arbiter.providers.zaleris.probe]
kind = "chat" # the default: a 1-token completion (kind = "models" is 0 tokens)
# model and url inherit: the allowlist's default model, the endpoint OpenCode
# itself uses; set them to probe somewhere else

[arbiter.providers.openkodo]
models = [{ id = "deepseek-v4.1-flash-1214" }]
[arbiter.providers.openkodo.windows.5h]
max_pct = 95
min_remaining = "0.50 usd"
[arbiter.providers.openkodo.windows.7d]
max_pct = 90
min_remaining = "2 usd"
[arbiter.providers.openkodo.windows.monthly]
max_pct = 90
min_remaining = "5 usd"
[arbiter.providers.openkodo.burn]
window = "7d"
hours = 48
used_max_pct = 80

[arbiter.providers.routerplus]
models = [{ id = "deepseek/deepseek-v4.1-flash-1214" }]
[arbiter.providers.routerplus.windows.pass]
max_pct = 95
[arbiter.providers.routerplus.windows.credit]
max_pct = 95
[arbiter.providers.routerplus.burn]
window = "pass"
hours = 72
used_max_pct = 80

[[arbiter.schedule]]
name = "weekday-night"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "00:00"
to = "08:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
[arbiter.schedule.thresholds.zaleris.windows.daily]
max_pct = 80

[[arbiter.schedule]]
name = "weekday-morning"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "08:00"
to = "11:00"
order = ["zai-coding-plan", "zaleris", "routerplus", "openkodo"]

[[arbiter.schedule]]
name = "weekday-noon"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "11:00"
to = "13:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]

[[arbiter.schedule]]
name = "weekday-doublepeak"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "13:00"
to = "17:00"
order = ["zaleris", "routerplus", "zai-coding-plan", "openkodo"]

[[arbiter.schedule]]
name = "weekday-evening"
days = ["mon", "tue", "wed", "thu", "fri"]
from = "17:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
[arbiter.schedule.thresholds.zaleris.windows.daily]
max_pct = 80

[[arbiter.schedule]]
name = "weekend-day"
days = ["sat", "sun"]
from = "00:00"
to = "17:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]

[[arbiter.schedule]]
name = "weekend-evening"
days = ["sat", "sun"]
from = "17:00"
to = "24:00"
order = ["zai-coding-plan", "zaleris", "openkodo", "routerplus"]
[arbiter.schedule.thresholds.zaleris.windows.daily]
max_pct = 80
```

Notes:

- The key of `[arbiter.providers.<id>]` is the quota provider id (the id the
  `quota` commands and the built-in specs use). `switch_provider` is the
  OpenCode provider id used in `POST /api/session/{id}/model`; it defaults to
  the key. `zai-coding-sleev` is what OpenCode calls the plan; its canonical
  provider, and the quota id, is `zai-coding-plan`.
- `order` names quota provider ids. The first entry in file order whose `days`
  and `from`–`to` cover the current time wins; overnight windows
  (`from > to`) wrap midnight and belong to the day they start on.
- `models` is the allowlist. `tier = "default"` models are switch targets;
  `tier = "flagship"` models are left to manual choice and a session on one
  is never moved while its provider is healthy.
- A schedule entry may override any provider/window limit for that time
  window under `[arbiter.schedule.thresholds.<provider>.windows.<window>]`.
  Only the fields present in the override replace the provider's values.
- Every window without its own `max_pct` gets `default_max_pct`. A window the
  spec does not report is not checked.
- `min_remaining` takes a string (`"0.50 usd"`) or a table
  (`{ value = 0.5, unit = "usd" }`). `measure` is `auto` (check both, skip a
  check the reading cannot support), `pct` or `remaining` (insist: a reading
  that cannot support it fails).
- A provider with no API key is skipped with reason `no credential for
  provider …`; it is not an error and does not stop the daemon.
- `enabled = false` keeps the config valid (it is still checked), and the
  daemon, `quota.routes` validation and the agent defaults are left alone.
- The model allowlist is authoritative. Every automatic switch, and every
  `[[quota.routes]]` target while the arbiter is enabled, must be a `default`
  tier model in this list.
- `burn` is optional and off unless configured ("Burn priority" below). Its
  `window` must be one the reading reports _with_ a reset time; `openkodo`
  monthly and `routerplus` credit report none, so they can never burn.

## Evaluation

`evaluate` is a pure function of the config, a clock, the quota snapshots and
the marks (held-out, down, burn); `mdrv-oc arbiter explain` prints exactly
what it returns.

Given the current time in the configured timezone:

1. Select the schedule entry in force and its `order` (see above). When no
   entry covers the time, the order is every provider in the order the
   schedule first mentions them, then the rest in config order.
2. Merge the entry's threshold overrides over each provider's window limits.
3. Judge every configured provider:

   | Health    | When                                                                                  | Target? | Sessions on it                        |
   | --------- | ------------------------------------------------------------------------------------- | ------- | ------------------------------------- |
   | `ok`      | fresh reading, every configured window passes                                         | yes     | stay, or move for a better pick       |
   | `spent`   | a window crosses `max_pct`/`min_remaining`, the reading is exhausted or at stop level | no      | move as soon as anything is picked    |
   | `unknown` | no reading yet, a failed or stale read, no windows                                    | no      | stay (nothing is known)               |
   | `off`     | disabled in config, or no credential                                                  | no      | move (unusable); disabled = unmanaged |

   A window passes when its `used_pct` is below `max_pct` and its `remaining`
   is at least `min_remaining`. A reading that reports no absolute value, or a
   different unit than `min_remaining` asks for, skips the check under
   `measure = auto` with a note, and fails under `measure = remaining`.
   A provider that is burning (below) is judged as if its burn window passed.
4. An `ok` provider is still not a target while it is _short_ (its primary
   window is projected to run dry within `min_eta_minutes` at the current burn
   rate) or _held out_ (below) — neither applies to a provider that is
   burning (below).
5. Pick the first eligible candidate in `order`; when a candidate is burning,
   the one of those whose window holds the most quota per hour left before
   its reset (below). If none is eligible there is no pick and nothing
   moves.

A provider is "fresh" when its snapshot is not stale (younger than twice its
interval), has no error, and has a `fetched_at_ms`.

### Held out (hysteresis)

A provider that crosses a limit is remembered as held out, per crossed
window, together with the window's `resets_at_ms`. It stays out until every
held window either reads below `resume_pct` or has started a new cycle (its
`resets_at_ms` changed). So a provider at 96% does not come back the moment a
new reading says 94.9%, and the weekly Z.AI window (a hard constraint once
the yearly plan ends on 2027-01-18) keeps the plan out until it actually
resets.

### Burn priority (use it or lose it)

Quota that resets is quota lost. A provider whose window is about to refresh
with most of it still unspent is worth using _now_, ahead of the order: a
5-hour window at 30% used with an hour to go is 70% that will never come
back. One rule per provider turns that on:

```toml
[arbiter.providers.zai-coding-plan.burn]
window = "5h" # the window to use down
hours = 1 # …while it resets within this many hours
used_max_pct = 90 # …and it is under this much used when the burn starts
```

The daemon starts a burn when, on a fresh reading — one that is neither
stale nor failed — the window's reset is within `hours` (the hour itself
counts) and the window is strictly under `used_max_pct` used — and the
provider is neither exhausted, at stop level, switched off nor marked down
(an expired mark does not count). The mark remembers the reset it was
entered against and is never re-checked against `used_max_pct`: the
threshold is where a burn starts, not where it ends, so nothing flaps at
the line. A burn lasts until

- the window refreshes — the reset it was entered against has passed, or a
  fresh reading shows the window on a different reset;
- the provider is spent hard (exhausted, or at stop level) or the breaker
  marks it down — it may burn again once that mark expires, if the window is
  still close.

A stale or failed reading neither starts nor ends a burn. Removing the rule
— or the provider — drops the mark, and so does `arbiter reset
--restore-config`.

While a provider burns, in order of precedence:

1. A manual choice is respected, as always.
2. The breaker wins: a provider marked down is `spent`, burn or not.
3. Burn outranks the schedule — the order, and its membership: a provider
   the entry in force leaves out can be picked — and the soft limits on the
   burn window: its `max_pct`/`min_remaining` (its own and the entry's
   override), a held-out mark, and the _short_ projection. The provider's
   _other_ windows still count: burning a 5-hour window does not spend a
   weekly one past its cap.

With several providers burning, the pick is the one whose window holds the
most quota per hour left before its reset — percent left ÷ hours left, so it
compares across providers and units — and at an exact tie the one first by
id. The others fall through as usual (next by urgency, then the order), and a
pick that is not a burn says so: `burn` is absent from `pick --json`. The
patched agent defaults follow the burn like any pick, and the log line says
which window: `agents build, plan → … (burn: 5h window)`. `arbiter status`
lists the burns under `burn:`.

`arbiter pick --at` reads the rules as they stand at that time, against the
current readings and with no marks: it shows what _would_ start a burn then,
not what the daemon is holding.

This borrows the word from the burn _rate_ (`burn_pct_per_hour`, how fast a
window is being used) and nothing else.

### Upstream failures (circuit breaker)

Usage endpoints only say how much quota was used — they cannot see a provider
that has run out underneath its own numbers ("Our provider has reached its
limit. Please try again shortly."). The arbiter keeps a small circuit breaker
for that failure class. A provider marked down becomes `spent` in the
decision, so the pick falls through and any session on it is moved off
immediately; the mark expires on its own.

Two ways to mark a provider down:

- `mdrv-oc arbiter fail PROVIDER [--minutes N] [--reason TEXT]` — by hand or
  from a script, the moment retries start failing. Default mark: 10 minutes.
  `--clear` brings the provider back ahead of the mark.
- An OpenCode plugin appends one JSON line per failure to
  `<state-dir>/arbiter-failures.jsonl`:
  `{"provider":"zaleris","at_ms":1769900000000,"error":"Our provider has reached its limit."}`.
  The daemon drains the inbox on every tick; two failures of the same
  provider within 10 minutes mark it down for 10 minutes, with the first
  error recorded as the reason. Lines may name the provider by its OpenCode
  id — the drain canonicalizes through `[arbiter.providers.<id>]
  switch_provider` (so `zai-coding-sleev` trips `zai-coding-plan`) — and
  unknown providers and stale lines are ignored. This file is the whole
  sensor contract. `mdrv-oc arbiter plugin` installs the plugin; see
  "The OpenCode plugin" below.

A down mark expires by time; recovery is assumed, not proven. With
`[arbiter] probe_interval_secs` set the daemon proves it instead: every
interval, one minimal request goes to the held provider — by default a
1-token chat completion (`max_tokens: 1`), which costs a few tokens and
exactly matches what a session would send. `kind = "models"` instead asks
for `GET /models`: 0 tokens, but it only proves the endpoint and the key.
A probe that succeeds (`200` and a non-empty reply) clears the mark
immediately — the log says `probe` / `ok — back in (was out: …)` — so a
provider comes back the moment it actually works, clock or no clock. A
failed probe is remembered (`status` shows the last result) and the mark
stands; probes never feed the breaker, so a flaky provider cannot mark
itself further down. The request goes to `[arbiter.providers.<id>.probe]
url` if set, else the provider's `baseURL` in the OpenCode config, else a
small built-in list of known endpoints; the key is resolved the same way
quota sources resolve theirs, and is never printed. `[arbiter.providers.
<id>.probe] enabled = false` opts a provider out. `mdrv-oc arbiter fail
PROVIDER --probe` marks down without an expiry at all: out until a probe
passes, however long that takes (`--clear` brings it back by hand).

### What sessions do with a pick

Enforcement runs every daemon tick (20 s), after the guard, and only touches
main sessions that are active and on an allowlisted model of a configured
provider. Everything else (subagents, idle sessions, other providers, models
outside the allowlist) is unmanaged.

- The pick's provider is `spent` or `off`: switch now (a _hard_ move).
- `unknown`: stay. Nothing is known, so nothing is risked.
- `ok` and the session is on the pick: stay. On a flagship model: stay.
- `ok`, but the pick is another provider: switch once the session has been on
  its current model for `min_stay_secs` (a _soft_ move; counted from when it
  arrived there — the arbiter's last switch, a guard route or a manual change).

A switch is `POST /api/session/{id}/model` followed by a steered synthetic
notice so the agent knows to continue there. The notice text is
`[quota.format] switch`, default:

> 🔀 mdrv-oc arbiter: your model was switched from {from} to {to} ({reason}).
> Continue the work there.

`{from}`, `{to}`, `{reason}` and `{schedule}` are the arbiter's placeholders;
the rest are the quota placeholders of the provider being left.

### Manual choice

When a session's model changes and the change is neither the arbiter's own
last switch nor a `[[quota.routes]]` route the guard applied this tick, it was
manual. It is respected for `manual_cooldown_secs` (30 min), logged as
`manual`, and only then does the arbiter move the session again.

### New sessions

New sessions inherit their agent's model, so each time the pick changes the
daemon patches `agents.<id>.model` for every id in `agents` through
`PATCH /api/experimental/config` (`{"agents": {"build": {"model":
"provider/model"}}}`). One PATCH per change; unchanged ticks do not rewrite
anything, and a failed PATCH is retried after five minutes.

This edits the highest-precedence global OpenCode config document, so it
persists: with the arbiter stopped, the last pick remains the default.
`mdrv-oc arbiter reset --restore-config` sets the patched agents back to
`null` (OpenCode's default model). `agents = []` turns the patching off.

### State and log

- `<state>/mdrv-oc/arbiter.json`: per session the model seen, the model the
  arbiter applied and when, `manual_until`; held-out providers; burn marks;
  probe records (per downed provider: when it was last probed and how the
  request went); the last patched model; the last decision. The guard's
  `guard.json` is unchanged.
- `<state>/mdrv-oc/arbiter.log`: one tab-separated line per action (`switch`,
  `manual`, `patch`, `held`, `released`), rotated at 512 KiB. `mdrv-oc daemon
  status` shows the last five.

## Absolute measurements

`WindowStat` carries `used`, `limit` and `remaining` in the provider's native
unit whenever the spec can expose them:

- OpenKodo: 5h/7d `limit` is `credits_per_5h_micros` / `credits_per_week_micros`
  scaled by 0.000001; `used` is derived from the percentage; `remaining` is
  `limit - used`. Monthly uses `credits_remaining_micros`. The unit is `usd`
  but means "plan $": 1,000,000 micros is $1 of list-price allowance, not cash.
  The `cost_*_micros` fields are never read.
- Z.AI: native credits when the response exposes them.
- Zaleris: coins.
- RouterPlus: `pass` and `credit` percentages from `/v1/usage/t3code`; the
  prepaid balance in `/v1/usage` is a later command-plugin enhancement.

## CLI

- `mdrv-oc arbiter pick` — evaluate now (with the daemon's held-out, down
  and burn marks) and print the chosen `provider/model`; `-j` prints the
  full `Decision`, whose `burn` map holds the marks and whose pick names
  the window it burns, when it does. Exit 0 with a pick, 5 without. This is
  the contract a Pi extension consumes.
- `mdrv-oc arbiter explain` — the same decision with every candidate's verdict,
  reasons and windows; the candidate chosen is `pick`, the next eligible ones
  say how far down the order they are (burning ones: how far down the
  urgency ranking).
- `--at WHEN` on either — a dry run of the schedule at another time (`HH:MM`
  today or tomorrow if already past, `YYYY-MM-DD HH:MM`, RFC 3339). The
  readings are the current ones and the marks are ignored, so what changes is
  the schedule, its thresholds, and whether a burn rule is within its hours.
- `mdrv-oc arbiter status [--offline]` — enabled or not, the entry in force,
  the pick, each provider's health, the patched defaults, held-out providers,
  providers burning, providers marked down, the last probe per held provider
  and the probe interval, tracked sessions (manual cooldowns included) and
  the recent log. Without `--offline` a provider whose reading is older than
  its interval is fetched first, so the command can wait on a slow provider;
  with it, only what the daemon last stored is read (staleness judged
  against now) and nothing waits — the form a screen refreshes with.
- `mdrv-oc arbiter fail PROVIDER [--minutes N] [--reason TEXT] [--probe] [--clear]`
  — take a provider out the moment its calls fail (see "Upstream failures");
  sessions on it are moved off and the pick skips it until the mark expires.
  `--probe` skips the clock: out until a request proves the provider back
  (needs `[arbiter] probe_interval_secs`), `--minutes` and `--probe` are
  exclusive.
- `mdrv-oc arbiter probe PROVIDER` — send one minimal request now and report
  how it went (`ok`/`fail` and the detail); exit 0 when it passes, 4 when it
  does not. The same request the daemon's probe tick sends.
- `mdrv-oc arbiter switch [--to PROVIDER/MODEL] [--session ID] [--reason TEXT]`
  — the agent-facing switch. With `--to`, any allowlisted default-tier model;
  flagship is refused (it is manual-only). Without `--to`, the current pick —
  this also drains the failures inbox first, so the plugin's `--auto` call
  sees a fresh breaker state. `--session` takes an id or unique id prefix;
  without it the session is inferred from the working directory (the one
  active top-level session whose `directory` is the cwd). The switch is
  idempotent (already there → no-op), refused for subagents, and recorded in
  the arbiter's state like its own switches — the daemon does not treat it
  as a manual choice.
- `mdrv-oc arbiter plugin [--dir DIR] [--force]` — install the bundled
  OpenCode plugin (below) into `~/.config/opencode/plugins/mdrv-oc-arbiter.mjs`.
- `mdrv-oc arbiter reset [SESSION] [--restore-config]` — forget manual
  cooldowns, held-out providers and session history, optionally returning the
  patched agents to OpenCode's default model.

### The OpenCode plugin

`mdrv-oc arbiter plugin` writes a single-file JS plugin
(`~/.config/opencode/plugins/mdrv-oc-arbiter.mjs`, default export
`{ id, setup }` — the shape that works on OpenCode 2 here). It registers the
`retry` hook, which OpenCode calls on every provider failure it considers
retrying (attempt 1 is the request itself):

1. Every failure is appended to `arbiter-failures.jsonl` — after two
   failures within 10 minutes the daemon's circuit breaker takes the
   provider out (the provider id may need the `switch_provider` alias, see
   "Upstream failures").
2. From the first retry onward, on the failure classes that will not heal
   by waiting (HTTP 402/429, `insufficient_coins`, "reached its limit"), it
   asks `mdrv-oc arbiter switch --auto --session <id>` to move this session
   to the current pick. `--auto` drains the inbox first, so the breaker
   trips inside the same call and the pick falls past the failing provider.
   OpenCode's own retry policy is untouched — the hook never vetoes it.

The plugin never throws into OpenCode: hooks that cannot register are
skipped, and any `mdrv-oc` error just leaves the retry to OpenCode's policy.
It is inert unless `[arbiter] enabled = true`.

- `mdrv-oc arbiter switch --to PROVIDER/MODEL` — phase 2, agent-initiated and
  allowlist-checked.

## Rollout

1. ✅ Arbiter config schema, absolute remaining values, RouterPlus spec, config
   patch client, arbiter core, daemon enforcement, CLI, docs.
2. ✅ OpenCode plugin (retry-driven breaker sensor + `--auto` failover) and the
   agent-facing `arbiter switch` command.
3. ✅ Pi virtual-model extension (`arbiter/auto`) using the same `pick --json` —
   shipped in npi's daemon (`NPI_PROVIDER=arbiter`), the first real Pi consumer.
4. ✅ Burn priority (v0.7.0): use a window down before it resets
   (`[arbiter.providers.<id>.burn]`), above the order, below the breaker.
5. ✅ Recovery probes (v0.7.1): a provider held down is let back in when a
   real minimal request succeeds (`probe_interval_secs`,
   `arbiter fail --probe`, `arbiter probe`); the one-line quota badge can
   show more than the primary window (`display`, `show_windows`,
   `quota check --all`).
6. Deferred: Chinese public-holiday table for OpenKodo off-peak, RouterPlus
   balance command plugin, history/audit views.
7. ✅ Nushell TUI (v0.8.0): a Nushell console for the configuration — the arbiter above all.

## Testing

- Config parsing and validation: timezone, overnight windows, allowlist,
  route-target rejection, `Amount` forms.
- Spec: OpenKodo absolute values, RouterPlus pass/credit windows, derived
  `used`/`remaining`.
- Policy (`quota::arbiter`): schedule selection (weekday/weekend/overnight,
  which day an overnight window belongs to), threshold overrides only in their
  entry, fallback order, absolute `min_remaining` and the cases a reading
  cannot support, no-credential, disabled, stale/failed/exhausted readings,
  held-out and its release, short ETA, flagship-only providers; burn
  priority: the entry edges, what it outranks and what it does not (other
  windows, the breaker, a hard stop), urgency ranking and ties, a pick that
  is not a burn never claiming one.
- Enforcement (`quota::arbiter::enforce`, against the mock server): hard and
  soft switches, notices, `min_stay_secs`, manual cooldown, guard routes
  counted as the arbiter's, subagent and unmanaged sessions left alone,
  config patch dedupe and backoff, held-out state, burn marks (hold past the
  threshold, end on refresh, the breaker, a hard spend, a removed rule; a
  stale reading neither way), log rotation, `reset`.
