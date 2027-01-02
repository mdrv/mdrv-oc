# mdrv-oc

Inspect and manipulate the OpenCode SQLite database.

A small Rust **library + CLI** that talks directly to the OpenCode session
database (`opencode.db`) to do things the TUI doesn't expose — moving a session
to another directory, and **bulk export/import of sessions** for sharing work
between devices.

This exists because recent OpenCode versions removed the ability to point an
existing session at a new working directory; the only official path is a
destination picker that lists _already-known_ projects. Editing the `session`
row's `directory` (and optionally `project_id`) directly is the reliable
workaround, and `mdrv-oc` makes it safe (backup + confirm by default).

> **Warning — LLM-assisted project.** This codebase was generated with AI
> assistance and has been tested against **OpenCode v1.17.x–1.18.x and
> v2.0.x**. The SQLite schema it relies on may change without notice; the
> transfer subcommands are located automatically on both major versions
> (`opencode export` on v1, `opencode session export` on v2). Use at your own
> risk and always keep backups.

## Install

From source:

```bash
cargo install --path .
# binary is `mdrv-oc`
```

macOS & Linux:

```bash
curl -fsSL https://github.com/mdrv/mdrv-oc/releases/latest/download/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://github.com/mdrv/mdrv-oc/releases/latest/download/install.ps1 | iex
```

Both scripts verify the download against the release's `SHA256SUMS.txt`,
install into `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\mdrv-oc`) and
offer to update your `PATH`. Pin a version with `--version X.Y.Z` /
`MDRV_OC_VERSION` (Windows: `-Version`).

Arch Linux (mdrv/alarm repo, static binaries for `x86_64` and `aarch64`):

```bash
sudo pacman -S mdrv-oc
```

macOS, Windows & other systems: grab a prebuilt archive from
[GitHub releases](https://github.com/mdrv/mdrv-oc/releases) and verify it
against `SHA256SUMS.txt`. Assets are named
`mdrv-oc-<version>-<rust-target>.tar.gz|zip` (e.g.
`mdrv-oc-v0.2.0-aarch64-unknown-linux-musl.tar.gz`) and contain the binary
plus this README and a
[carapace](https://github.com/carapace-sh/carapace-bin) completion spec.
Prebuilt targets: Linux musl `x86_64`/`aarch64`, macOS `x86_64`/`aarch64`
(Apple silicon & Intel), Windows MSVC `x86_64`/`aarch64` (`.zip`).

## Quick start

```bash
# list recent sessions (newest first)
mdrv-oc session list

# show one session (exact id, id prefix, slug, or title substring)
mdrv-oc session show mighty-wizard

# move a session's directory, passing it as an argument
mdrv-oc session mv mighty-wizard /x/g/some-other-dir

# ...or be prompted for the directory interactively
mdrv-oc session mv ses_0b8dc33a7

# export sessions: selectors, --filter, or an interactive multi-select menu
mdrv-oc session export mighty-wizard clever-garden --out ~/transfer
mdrv-oc session export --filter "libhogweed" --yes        # --out falls back to $MDRV_OC_OUT
mdrv-oc session export --out ~/transfer          # numbered menu: "1,3-5" or "all"

# see what's inside the sync dir before importing (no DB writes)
mdrv-oc session inspect /x/m/oc
2026-09-22  ses_f5a323ad…  Implementasi awal chat app…  /x/g/ny26  (243.1 KB)  [in db]  <- 2026-09-22_clever-canyon_ses_f5a323ad.json.zst

# import on the other device (from the project's directory!):
cd /x/g/my-project && mdrv-oc session import ~/transfer --yes
opencode -s ses_0b8dc33a7                        # resume where you left off

# ...or re-anchor without cd:
mdrv-oc session import ~/transfer --into /x/g/my-project --yes

# keep a synced directory converged (pull newer exports, push newer sessions):
export MDRV_OC_OUT=/x/m/oc                       # set once in your shell profile
mdrv-oc session sync /x/m/oc
```

All commands take `--json` / `--pretty` / `--quiet`, and `--db <PATH>` to point
at a non-default database.

## Session transfer

OpenCode ships one-session-at-a-time transfer commands, but only one at a time
— and their location moved in v2 (`opencode export <id>` on v1.17–1.18,
`opencode session export <id>` on v2; mdrv-oc detects which via `--version`).
`mdrv-oc` wraps them for bulk transfer and keeps the format exactly what your
installed `opencode` produces/expects (the schema drifts between versions, so
mdrv-oc never serializes sessions itself).

- **export** writes one self-describing file per session into `--out`
  (`$MDRV_OC_OUT` if set, else `.`), named `YYYY-MM-DD_<slug>_ses_<id8>.json.zst` — the session's _start_
  date in your local timezone, its slug, and the first 8 chars of the id
  (plain `.json` with `--no-compress`; session JSON compresses 4–8x). Custom
  names: `--name "my-name"` on a single-session export, or answer
  `custom file names?` in the interactive batch flow (empty = default).
- **Re-exports converge.** The out dir is indexed by the session id found
  _inside_ each file — file naming doesn't matter. A newer session overwrites
  its older copy, an equal copy is reported `up-to-date` and skipped, and an
  on-disk copy _newer_ than the DB row is kept. When one session already has
  several copies under different names, all of them are listed as a reminder.
- **import** takes files _or_ directories (a directory covers every `*.json` /
  `*.json.zst` inside). `.json.zst` files are detected by magic bytes and
  decompressed transparently — no extra flags. Invalid files are skipped with
  a warning. The preview dedupes multiple files of the same session (newest
  wins, others shown as `dup`), compares each against the DB (rows: `[new]`,
  `[newer — refresh]` selected by default; `[up-to-date]`, `[older — skip]`,
  `[dup — skip]` skipped by default), and asks `import which?` — answer `y`
  for the recommended set, `all` for everything, or a row spec like `1,3-5`.
- **v1 exports import into v2** — upstream v2 rejects v1-era export files (its
  schema needs `info.location` and a different message shape). mdrv-oc detects
  v1 payloads and converts them in flight: `location` is synthesized from the
  recorded directory, `{info, parts}` envelopes become flat v2 messages, and
  `step-start` / `step-finish` parts are dropped. v2 payloads pass through
  untouched, so the same command handles archives from both eras.
- **import wants opencode 2.1+** — v2-era exports from before 2.1 store
  compaction summaries in `metadata.recent`; 2.0.x importers reject those with
  a `SchemaError` (they require a top-level `recent`), while 2.1+ importers
  decode them natively. mdrv-oc passes v2 payloads through untouched and, when
  the CLI still rejects one, appends a hint to update opencode instead of
  translating schemas it doesn't own.
- **sync** — `mdrv-oc session sync <dir>` runs the whole two-device loop in
  one command: pull (import files newer than their DB copy) then push (export
  sessions newer than their on-disk copy), with a combined preview and one
  confirmation. Everything already converged is skipped, so re-running after
  every sync is cheap. `--filter TEXT` limits the push side, and
  `--existing` bounds it to sessions the dir already holds — syncing a
  device's copy never spawns exports for the whole database.
- **inspect** — `mdrv-oc session inspect <file|dir>...` prints what each
  export contains (date, id, title, working directory, size, `[in db]`) by
  streaming only the `info` object out of the (transparently decompressed)
  file. No DB writes, no `opencode` subprocess.

## Prompt scheduler

mdrv-oc can send prompts into a **running** OpenCode session — right now or
on a schedule — through the background service's HTTP API. This absorbs the
old `opencode-prompt` / `opencode-sessions` Nushell helpers.

```sh
# send now (session picker opens when --session is omitted)
mdrv-oc session prompt -s ses_ff67b028 run the full test suite

# schedule one-shots (--at / --in); the daemon delivers when due
mdrv-oc session prompt -s ses_ff67b028 --at "tomorrow 07:00" nightly refactor pass
mdrv-oc session prompt -s ses_ff67b028 --in 45m poke the CI branch

# create a fresh session in a project (--new); delivery runs `opencode run`
# there, so scheduling and delivery work without a running server
mdrv-oc session prompt --new --dir /g/pi27 --title "nightly sweep" --at "tomorrow 07:00" run the full test suite and report failures

mdrv-oc daemon                        # foreground watcher (ctrl-c to stop)

# housekeeping
mdrv-oc session prompt list           # pending first, then delivered/failed
mdrv-oc session prompt edit sch_21d --in 2h --text "new wording"  # retime/rewrite
mdrv-oc session prompt cancel sch_21d # id or unique prefix
mdrv-oc session list --server         # sessions from the server, not the DB
```

The console ships inside the binary — `mdrv-oc tui` runs it (Nushell 0.118+
on `PATH` is the only requirement), so an installed `mdrv-oc` always carries
its matching console. Three pages, refreshed every second from the daemon's
own store: **Queue** (pending/recent prompts with `d` cancel, `f` fire now,
`e` edit in `$EDITOR`, `+`/`-` schedule nudges, a live preview of the
highlighted prompt), **Quota** (per-provider badges, `quota status
--offline` detail in the preview) and **Arbiter** (the pick and every
provider's standing, with `f` hold down N min, `p` hold until a probe
passes, `c` clear, `o` probe now — one real request behind a confirm — and
`s` switch a tracked session). `/` filters, `tab` aims the visible page's
table, `mdrv-oc tui extract` writes the script out for customizing; a copy
at `~/.config/mdrv-oc/console.nu` (or `$MDRV_OC_CONSOLE`) replaces the
embedded one. The console's actions call the very binary that opened it.
See [docs/nushell-console.md](docs/nushell-console.md).

- **Server discovery needs no config:** mdrv-oc reads the running service's
  registration file (`$XDG_STATE_HOME/opencode/service.json` — url + password,
  the same contract upstream clients use). Override with `--url` or
  `$MDRV_OC_SERVER_URL` (+ optional `$MDRV_OC_SERVER_PASSWORD`) to target a
  remote server, e.g. through an SSH tunnel.
- **Scheduling** is one-shot: `--at` (RFC3339, `YYYY-MM-DD HH:MM`, bare
  `HH:MM` — today if still future, else tomorrow — or `tomorrow HH:MM`) and
  `--in` (`90s`, `45m`, `2h`, `1d`, compounds like `1h30m`), all local time.
  Scheduling warns when no daemon is running; overdue one-shots fire late
  once, failed deliveries retry every 60 s up to 10 times and then show the
  error in `list`. Prompting a busy session is safe — upstream parks/steers
  queued prompts.
- **The queue** is one JSON file, `<data>/mdrv-oc/schedule.json` (flock-guarded
  against the daemon; override the directory with `$MDRV_OC_DATA_DIR`). The
  daemon is deliberately foreground-only and single-instance — no hidden
  systemd units to forget about.
- **Agent/model switching is opt-in**: `--agent NAME` / `--model PROVIDER/ID`
  switch the target session right before the prompt; otherwise the session
  keeps its current setup (no hardcoded model map).
- **`--new` creates the session it prompts**: `session prompt --new --dir DIR`
  schedules (or delivers) the prompt as the _first turn of a new session_
  created by running `opencode run` in `DIR` — the directory _is_ the project,
  so no running server is needed at schedule or delivery time. `--title`
  names the session; `--agent`/`--model` are passed through to the run.
  Until delivery the job has no session id, so retargeting it with
  `session prompt edit --session` is refused (retime and rewrite are fine),
  and after delivery `list` shows the created session's id.
- Quirk: a prompt whose _first word_ is literally `list`, `cancel` or `edit`
  parses as a subcommand — pass that text via `--file` instead.
- `session prompt edit` takes its text from `--text`, `--file`/`-`, and changes
  only what you pass; a past due time is accepted with a warning (it fires on
  the next daemon tick).

- Like upstream import, an imported session is **re-anchored to the project of
  your current working directory** — the original machine's paths are ignored,
  so no path remapping is needed. Run the import from inside the project, or
  pass `--into <dir>` to re-anchor without `cd` (`session sync` keeps each
  session in its own directory).
- **Gotcha (v1.18.x):** `opencode export` truncates at exactly 128 KiB when its
  stdout is a pipe, so mdrv-oc redirects the child's stdout straight into the
  output file — don't pipe `opencode export` yourself.
- Requires the `opencode` binary in `PATH` (override with `--opencode-bin`);
  a `--db` override is propagated to the child via `OPENCODE_DB`.
- **v2 + running service:** a global `opencode serve --service` daemon proxies
  upstream v2 session subcommands and uses the database it was started with,
  **ignoring `OPENCODE_DB`**. mdrv-oc therefore passes upstream's
  `--standalone` flag (private server) whenever a `--db` override is set, so
  sandboxed imports/exports always talk to the database you named. The normal
  no-`--db` flow is unaffected either way.
- **OpenCode v2 note:** upstream v2 keeps sessions in its own `session_v2`
  table and stops writing the legacy `session` one. mdrv-oc reads
  `session_v2` whenever the table exists (v1 databases only have `session`),
  so v2-era sessions — including fresh imports — are listed, resolvable, and
  exportable. `session move` writes the active table and mirrors the change
  into the legacy one when it still holds the row.
- Not carried by the export format: todos, share URLs, pending inputs,
  `parent_id` linkage. None of these block continuing a session.

## Quota

mdrv-oc reads your LLM provider quotas and tells you how close to the limit
you are — `zai-coding-plan` (GLM), `zaleris` and `openkodo` are built in, and
any other provider is one TOML file away (no code).

```sh
mdrv-oc quota check                # ask every provider now, store the readings
mdrv-oc quota check zai zaleris    # providers by id, alias or unique prefix
mdrv-oc quota status               # cached readings; refresh only what is stale
mdrv-oc quota status --offline     # cached readings, no network at all
mdrv-oc quota history              # 24 h sparkline of the kept primary readings
mdrv-oc quota history zai --hours 6
mdrv-oc quota watch                # live redraw loop (Ctrl-C to stop)
mdrv-oc quota watch --interval 2 --format detail
mdrv-oc quota list                 # sources in effect + where keys come from
mdrv-oc quota check --format detail        # per-window table with bars
mdrv-oc quota check --template '{label} {pct}'   # any template ({bar} {reset_in} …)
mdrv-oc quota check --all                  # every window in the one-line badge

# try a spec against a recorded response, no network needed
mdrv-oc quota test --spec ./myprovider.toml --fixture response.json

# a new provider: scaffold, then audit against a real response, path by path
mdrv-oc quota spec new myprovider --url https://api.example.com/v1/quota
mdrv-oc quota spec doctor myprovider --fixture response.json
mdrv-oc quota doctor myprovider                  # the same audit, live
mdrv-oc quota doctor --all                       # every configured source at once
```

The exit code follows the worst level — `0` ok, `3` warn, `4` stop, `5`
unknown — so scripts and tab bars can react without parsing output.

### The guard

While the daemon runs, it watches the readings on every tick: sources older
than their interval are refreshed, and running sessions (the server's active
set) are mapped to their provider through the server's canonical provider
ids. A session whose provider reaches `warn_pct` is warned once per window
with a steered synthetic message ("wrap up now — finish the step you are on,
write a short handoff note, then stop and wait for the reset"); at
`stop_pct` it is interrupted on top. Sessions whose provider has no source
are never touched, and idle sessions are never started.

Subagents (sessions with a parent) cannot re-plan their work, so by default
they get the warning but are never interrupted. Scheduled prompts aimed at a
provider at stop are **held** instead of delivered — no retry burned, the
reason shows in `session prompt list` (`held: Zaleris quota is exhausted —
held until it resets`), and the job flows normally once the provider
recovers. Each warn/interrupt is deduped in `<state>/mdrv-oc/guard.json`
(one entry per session, provider and window), so a new window cycle warns
again.

A session the guard interrupted gets one "quota is back" message when the
provider reads under `warn_pct` again, and — with `quota.guard.resume_at_reset`
(default on) — even one second after the exhausted window's reset time,
without waiting for a fresh reading. `quota.guard.resume_message` overrides
that text. Every action lands in `<state>/mdrv-oc/guard.log` (rotates at
512 KiB); `mdrv-oc daemon status` shows the last few.

Routes move a session to another provider's model instead of dying with
its quota — useful when one provider runs out at 97 % but another has
room:

```sh
mdrv-oc config set quota.guard.enabled false          # turn the guard off
mdrv-oc config set quota.guard.subagents interrupt    # warn | interrupt | ignore
mdrv-oc config set quota.guard.hold_scheduled false   # deliver into a dead quota anyway
```

If the config file itself cannot be read or does not parse, the daemon keeps
running but the guard and the arbiter stand down, and **every scheduled
prompt is held** until it parses again — nothing is sent into a quota it
cannot see. `mdrv-oc daemon status` names the error, and
`mdrv-oc session prompt list` shows the jobs as `held`.

```toml
# ~/.config/mdrv-oc/config.toml
[[quota.routes]]
from = "zai-coding-plan" # canonical id or alias
at = "warn" # "warn" (default) or "stop"
model = "zaleris/deepseek-v4.1-flash-1214" # target PROVIDER/MODEL

# A rule for one session only (by id, or by a piece of its title). Those
# are tried before the global rules and never touch another session.
[[quota.routes]]
from = "zai-coding-plan"
title = "mdrv-oc"
model = "openkodo/deepseek-v4.1-flash-1017"
```

A routed session's model is switched (`POST /api/session/{id}/model`) once
per window cycle and the agent is told where it now runs
(`[quota.format] route` template, `{target}` holds the target model). A
target whose provider already reads warn or stop is skipped, so a chain
is just more rules: `zai → zaleris`, then `zaleris → openkodo`. When every
target is busy the session gets the plain warning instead.

The warn/stop texts come from the `[quota.format]` templates and are
per-provider overridable together with the thresholds — warn at 90 %,
interrupt at 97 % for one provider only:

```sh
mdrv-oc config set quota.providers.zaleris.warn_pct 90
mdrv-oc config set quota.providers.zaleris.stop_pct 97
```

### Burn rate and time left

Every good reading of a provider's primary window is kept for 24 hours
(`<state>/mdrv-oc/quota.json`) and summarised by `quota history` as a
sparkline; `quota watch` redraws the readings (and their countdowns) on a
timer while only fetching each provider when its interval is due. Two
readings at least five minutes apart
give a burn rate (used-percent per hour, over the last 30 minutes of the
current window cycle) and from it the time until the window is full:
`burn_pct_per_hour` and `eta_ms` in `quota status --json`, `{rate}`, `{eta}`
and `{burn}` in templates (`{burn}` is a ready-made line and sits in the
default `detail`). Nothing is extrapolated while the quota sits still or
right after a reset.

Percent is not the only way to warn. `warn_minutes` / `stop_minutes` (in
`[quota]`, per provider in `[quota.providers.<id>]`) warn or stop when fewer
minutes remain at the current pace, whichever comes first with the percent:

```toml
[quota]
warn_minutes = 20
stop_minutes = 5
```

### Quota configuration

One TOML file (`config path` prints where; `config get/set/unset` edit it in
place, comments preserved; `config edit` opens it in `$VISUAL`/`$EDITOR`,
starts a new one from a commented skeleton, and parses it on the way out;
`config apply --file DRAFT` replaces it with a whole document once that
parses, keeping the previous file as `config.toml.bak` — and with `--base`
it refuses when the file changed since the draft was taken):

```sh
mdrv-oc config set quota.warn_pct 90                     # global thresholds …
mdrv-oc config set quota.providers.zaleris.warn_pct 80   # …or per provider
mdrv-oc config set quota.providers.zaleris.stop_pct 95
mdrv-oc config set quota.providers.zaleris.interval_secs 120
mdrv-oc config set quota.commands.kiro.command '["bun", "run", "~/x/kiro.ts"]'
```

```toml
[quota]
warn_pct = 97 # warn threshold, percent used (default 97)
stop_pct = 99 # stop threshold, percent used (default 99)
interval_secs = 60 # minimum seconds between fetches

[quota.providers.zaleris]
warn_pct = 90 # per-provider overrides, e.g. warn at 90 …
stop_pct = 97 # …and stop at 97
interval_secs = 300

[quota.commands.kiro] # a command plugin: prints one snapshot as JSON
command = ["bun", "run", "~/x/kiro.ts"] # bun ≥ 1.5 runs TS directly
label = "Kiro"
```

- **API keys are never printed, logged or stored by mdrv-oc.** Per provider
  the key is resolved from: the running OpenCode server (provider
  `settings.apiKey`, then the credential API), `~/.config/opencode/opencode.json{c}`,
  the OpenCode credential DB, `auth.json`, the provider's environment
  variables (`$ZHIPU_API_KEY`, `$ZALERIS_API_KEY`, `$OPENKODO_API_KEY`), and
  finally the spec's `[[credentials]]` env/command entries.
- **A new provider is a file, not code**: drop a spec like
  `src/quota/builtins/zaleris.toml` into the spec dir (`quota.d/` next to the
  config) and it shows up in `quota list`. `quota spec new <id> --url …`
  writes a commented scaffold there that already parses; `quota spec doctor`
  (`quota doctor` for short) checks every path of it against a saved or live
  response and says which ones resolved. A spec describes the request, the
  header the key goes into, which JSON paths hold the numbers, exhausted
  rules, and windows; computed percentages use a small expression language
  (`used_pct = { expr = "100 * (1 - total / (plan + exchanged))", vars = { … } }`).
  A window can also declare `remaining = "path"`: when `used` is omitted it
  is derived as `limit - remaining` (and when `limit` is omitted,
  `used + remaining`), so credit plans can show `used / limit` from an
  "included / remaining" response without another expression.
- Paths: config `$MDRV_OC_CONFIG` > `$XDG_CONFIG_HOME/mdrv-oc/config.toml`
  (`~/.config/…`); specs `<config dir>/quota.d/*.toml`; store
  `$XDG_STATE_HOME/mdrv-oc/quota.json` (`$MDRV_OC_STATE_DIR` overrides).
- Output is coloured only on a terminal (`--color always|never` to force);
  `--json`/`--pretty` print the snapshot contract (`schema`, `windows[]`,
  `level`, `fetched_at_ms`, …) that command plugins must print on stdout too.

## Model arbiter

While the quota guard only reacts when a provider runs low, the arbiter
actively picks the best allowlisted model for the time of day and provider
quota, patches it as the default for new OpenCode sessions, and moves running
sessions onto it. See [docs/arbiter-design.md](docs/arbiter-design.md) for
the full design and a complete example config.

```console
$ mdrv-oc arbiter pick --at "14:00"   # what the policy picks at 14:00
zaleris/deepseek-v4.1-flash-1214
$ mdrv-oc arbiter explain             # the decision, every candidate's verdict
$ mdrv-oc arbiter status              # what the daemon has done
$ mdrv-oc arbiter fail zaleris --minutes 10 --reason "upstream limit"
$ mdrv-oc arbiter fail zaleris --probe # hold until a real request succeeds
$ mdrv-oc arbiter probe zaleris        # test a provider with one request
$ mdrv-oc arbiter plugin              # install the OpenCode plugin
$ mdrv-oc arbiter switch --to zai-coding-sleev/glm-5.3-flash
$ mdrv-oc arbiter reset --restore-config
```

The daemon (already running for the scheduler) evaluates the policy every
tick: holds a provider out once it crosses a limit (until the window recovers
or restarts), marks one down on repeated upstream failures
(`arbiter fail`, or the `arbiter-failures.jsonl` inbox a plugin can append
to), respects manual `/model` choices for a configurable cooldown, and keeps
subagents and sessions outside the allowlist alone. `arbiter reset
--restore-config` puts the patched agents back to the model they had before.

Quota that resets is quota lost, so a provider whose window is about to
refresh with most of it unspent is picked ahead of the order:
`[arbiter.providers.<id>.burn]` names the window, how close to its reset and
how much used is still worth burning down. The burn holds until the window
refreshes, the provider is spent hard, or the breaker takes it down.

Recovery from an outage is proven, not assumed: with
`[arbiter] probe_interval_secs` the daemon sends a held provider one minimal
request (a 1-token completion by default) every interval and clears its down
mark the moment one succeeds. `arbiter fail zaleris --probe` holds a broken
provider out with no expiry at all — back the instant a request passes, not
when a clock runs out.

```console
$ mdrv-oc arbiter probe zai-coding-plan   # one minimal request, now
arbiter: probe zai-coding-plan — ok (ok)
```

The installed OpenCode plugin feeds the failure inbox from OpenCode's retry
hook and moves a failing session to the current pick from the first retry on
(`402`/`429`/`insufficient_coins`/"reached its limit"), so an outage costs
one failed round-trip instead of a retry loop. Agents can also fail over
themselves: `mdrv-oc arbiter switch --auto` (or `--to PROVIDER/MODEL`).

## Safety

OpenCode's DB runs in WAL mode. **Quit every running OpenCode process** before
mutating it — concurrent writers have caused real corruption in the wild. By
default `session mv` and `session import` write a `<db>.bak` copy first and ask
for confirmation; pass `--yes` to confirm, `--no-backup` to skip the backup,
`--dry-run` (mv only) to only print the planned change. `session export` never
writes to the DB.

## Shell completion (carapace)

Dynamic completion is provided via a hand-crafted carapace spec
([carapace](https://carapace.sh) must be installed). Session selectors
complete to live `id — slug — title` candidates from the DB, `project show`
completes project ids, and paths/directories complete on `mv`/`export`/`import`
slots. Install with:

```sh
mkdir -p ~/.config/carapace/specs
mdrv-oc completion > ~/.config/carapace/specs/mdrv-oc.yaml
```

The spec is baked into the binary (`include_str!` of `specs/mdrv-oc.yaml`), so
re-run the install line after upgrading to stay in sync. Dynamic candidates
come from the hidden `mdrv-oc __complete <sessions|projects>` subcommand;
completion always targets the default DB (`--db` is not visible to the `$()`
exec macro). Note for `session import`: complete `.json`/`.zst` files or
directories from the project root on the target device.

## Library

```rust,no_run
# use mdrv_oc::{Db, SessionSelector, session, pathutil};
# fn main() -> anyhow::Result<()> {
let mut db = Db::open_default()?;
let sess = session::resolve(&db, &SessionSelector::parse("mighty-wizard"))?;
let new_dir = pathutil::normalize_directory("/x/g/new-dir")?;
session::session_move(&mut db, &sess.id, &new_dir, None, false)?;
# Ok(())
# }
```
