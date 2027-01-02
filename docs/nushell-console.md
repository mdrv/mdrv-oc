# Prompt-queue console (Nushell TUI)

`nu/console.nu` is the terminal console for the prompt queue. It is a plain
Nushell script on top of the `tui` command family (Nushell 0.118+), so the
binary ships no UI code at all — the console is one file you can read, edit,
or copy into your own config.

## Requirements

- Nushell **0.118 or newer** (`tui` builders, `tui run`, `tui debug`).
- `mdrv-oc tui` needs nothing else: the script is embedded in the binary and
  is handed to `nu` with `$env.MDRV_OC_BIN` pointing at the opening binary,
  so every action calls exactly the program that started the console.
- Running a copy directly (`nu console.nu` from a checkout or an extraction)
  additionally needs `mdrv-oc` on `PATH` — every action is a plain CLI call
  (through `$env.MDRV_OC_BIN` when set, PATH otherwise); the daemon keeps
  running independently and picks up whatever the console changes.

## Run it

```nu
mdrv-oc tui                     # open the console (script embedded in the binary)
mdrv-oc tui --debug             # …and print the exit record (action, focus, values) after quitting
mdrv-oc tui extract             # write the script out to customize it

Quitting is quiet — the console swallows the TUI's exit record unless
`--debug` asks for it (the record shows action, focus, selected row and
widget values; handy when customizing the script).
mdrv-oc tui extract ~/mine.nu   # …or somewhere else (--force overwrites)
nu nu/console.nu | get selected?.id   # from a checkout: take the picked id
```

`mdrv-oc tui` prefers a customized copy: it checks `$MDRV_OC_CONSOLE`, then
`<config>/mdrv-oc/console.nu` (that is `~/.config/mdrv-oc/console.nu` by
default), and falls back to the embedded script, which it writes to
`~/.cache/mdrv-oc/console.nu` on its way out — handy for `use`-ing it in the
headless checks below without a checkout. `$MDRV_OC_NU_BIN` overrides which
`nu` is launched, and extraction refuses to clobber an existing file unless
`--force`, since the copy may hold hand edits.

```
1 / 2 / 3 / 4       pages: Queue, Quota, Arbiter, Schedule
[ / ]              previous / next page
arrows / hjkl      move            tab        aim the visible page's table
d                  cancel          e          edit in $EDITOR
f                  fire now (Queue) · hold down N min (Arbiter)
+ / -              nudge due ±15 minutes
p                  hold down until a probe passes (Arbiter)
c                  clear a down mark (Arbiter)
o                  probe now (Arbiter)
s                  switch a tracked session (Arbiter)
a                  the arbiter settings editor (Arbiter)
/                  filter (search box, Esc leaves)
r                  refresh now     Enter      submit a dialog (a page table ignores it)
q / ctrl+c         quit
```

The console refreshes itself every second. Each page's read is one offline
CLI call against the store the daemon already keeps (`session prompt list`,
`quota list`, `arbiter status --offline`), so the console does no network
work of its own. Pages share one data list: the refresh hook returns the
visible page's rows, so a freshly switched page fills in on the next tick
(press `tab` to aim its table right away). A failed action (say, cancelling
a prompt that was just delivered) shows up as `error: …` on the status bar
and the console stays open.

`f` on the Queue page moves the highlighted prompt one second into the
future (`session prompt edit --in 1s`), so the daemon delivers it on its
next tick; it works on delivered and failed prompts too, which makes `f`
the requeue button. `e` opens the prompt's text in `$env.VISUAL` or
`$env.EDITOR` and saves it back with `session prompt edit --file`; without
an editor configured it shows an error on the status bar. `+` and `-`
shift a pending prompt by 15 minutes (they resolve the current due time
from the queue, so they can be repeated).

## The Arbiter page

One row per candidate provider — `provider`, `health` (`ok`, `spent`,
`unknown`…), `standing` (`pick`, `2nd choice`, `burning daily`, `held out`,
`4th burn choice`…) and `use` (the window shares). The two header lines
above the table follow the highlighted row: the **policy** line (schedule,
entry window, why the provider stands where it does) and the **defaults**
line (what the daemon patched for the `build`/`plan` agents, and when).
The preview shows the full detail: model, place in the order, every quota
window with its limits and reset, and any down/probe marks with reasons —
the same text `mdrv-oc arbiter explain` would give, without leaving the
console.

Actions on the highlighted provider, each behind a dialog:

```
f   hold down for N minutes   (asks for N; `arbiter fail --minutes N`)
p   hold down until a probe passes (`arbiter fail --probe`)
c   clear the down mark        (`arbiter fail --clear`)
o   probe now                  (`arbiter probe`; one real request, ~1 token)
s   switch a session to this provider (`arbiter switch --to … --session …`)
```

`o` shows a Yes/No confirm first — the probe is a real request against the
provider — and ends with a notice of the result. `s` lists the sessions the
daemon tracks and switches the ones you mark. With the arbiter disabled the
page shows one placeholder row (`standing: off`); an unreachable `mdrv-oc`
degrades to an `(arbiter status failed)` row instead of an error.

## How it fits together

- **Rows** come from `mdrv-oc session prompt list --json`, pending first, then
  the 20 most recent finished prompts. Each row keeps the full prompt `text`,
  so the preview pane shows it without another CLI call; the visible `id` is
  a short prefix, while the row record carries the full id in `job`. Jobs
  scheduled with `--new` have an empty `session` until they run (their `dir`
  field names the project the session will be created in), so the session
  column is blank for them — cancelling, retiming, and firing still work.
- **Actions** are `session prompt cancel` and `session prompt edit`, bound
  with `tui bind`. Every CLI call goes through a small `cli` wrapper
  (`run-external $env.MDRV_OC_BIN …`, falling back to PATH) so actions never
  hit a different `mdrv-oc` than the one that opened the console. Flags are
  quoted strings there (`"--json"`): unquoted, Nushell would parse them as
  flags of the wrapper itself. Hooks silence the CLI's stdout (printing
  would draw over the screen) and return the fresh rows, which redraws the
  table in place.

## The settings editor

`a` on the Arbiter page opens an editor over the whole `[arbiter]` surface:
general knobs, per-provider models, windows, burn and probe rules, and every
schedule entry with its days, order and thresholds. Each item is labelled in
plain words with its current value; numbers, choices and provider lists are
edited in dialogs (`Esc` leaves a dialog, picking "(back)" steps out a
level). Changes are held in a draft copy of the config; `apply` first runs
`config apply --dry-run` (parse + validate) and asks for confirmation, then
lands the file — a bad draft is refused and the live config is never half
written, and the previous file is kept as `config.toml.bak`. `edit the whole
file in $EDITOR` is the escape hatch for anything the dialogs do not cover.
Applying the draft loses comments (structure and values are kept; the
previous file, comments and all, stays in `config.toml.bak`) — a
hand-commented file is best edited with `config edit`.

## The Schedule page

A read-only, human-readable view of `[[arbiter.schedule]]` — read straight
from the config file, no daemon call for the entries themselves. Each row is
one entry: when it is in force (days, span) and the provider order it
enforces, and the preview spells it out in words ("1st choice
zai-coding-plan", "its daily window at most 80.0% used"). The row whose entry
the arbiter is using right now carries a `●` in the pick column; that mark
comes from `arbiter status --offline`.

- **Editing** reuses the same CLI: `e` writes the row's `text` to a temp
  file, runs `$env.VISUAL`/`$env.EDITOR` on it (`run-external`), and saves
  with `edit --file`; `+`/`-` recompute the absolute due time from the row's
  `due_ms` (`into datetime` reads epoch **nanoseconds**, so multiply by
  1e6; `date to-timezone local` keeps the console honest across zones) and
  pass `--at`, which is minute-precision.
- **Filtering** is `tui search --bind /`, scoped to the whole canvas.
- **Focus** is resolved when the tree is built, before the refresh hook's
  first run — so `main` pipes the starting rows in, and every page's rows
  end in a placeholder when empty (a table with no rows cannot take focus
  and the search box would steal the keyboard). The refresh hook also aims
  the visible page's table when a hidden page's still holds focus; a bind
  hook's `$state.page` can lag behind a page the user just switched to, so
  the `tab` bind aims focus only and lets the next tick bring the rows.
- **The quota footer** is the bottom row of the layout: a static label whose
  text is `quota-line`, i.e. `mdrv-oc quota status --offline --format line`
  joined onto one line (`GLM 73.0% · resets in 1h57m · Zaleris 0.1% …`). It
  reads the store the daemon already refreshes, so the console does no
  network work of its own; an exit code that is not 0/3/4/5 degrades to
  `quota: unavailable, rc N`, and a missing binary shows
  `quota: mdrv-oc not on PATH`. Two Nushell gotchas are baked into the
  comment there: `(exit …)` inside a `$"…"` string would quit the shell
  (it parses as the builtin `exit` command), and interpolation parens may
  only hold expressions — keep words like `rc` outside them.
- Creating prompts stays with the CLI (`session prompt … --at/--in`); the
  console is for watching and adjusting the queue.

## Testing changes headlessly

`tui debug` runs the widget tree without a terminal and replays keys, so
console changes can be checked in CI-style one-liners:

```nu
use nu/console.nu *
# render at a fixed size and look at the screen
build | tui debug --size [110 26] | get screen
# press d (cancel) against a scratch data dir
$env.MDRV_OC_DATA_DIR = "/tmp/scratch"
build | tui debug --keys [d] --size [110 26] | get rows
```

`rows` is the number of visible rows — after a successful `d` it drops by
one. The result record also carries `selected`, `values` (per-widget state),
`screen`, and `widgets` (geometry), which is enough to assert layout changes
without a pty.

The gate's own check is `scripts/console-check.nu`. It is pure nu: it builds
the tree and pins every widget id and each page's rendered headers, then
answers the four reads through `scripts/fake-mdrv-oc.nu` — a fake `mdrv-oc`
behind a generated sh shim (`nu script.nu` needs `--` before script args,
because nu eats trailing flags like `--json` itself) — asserting the
placeholder rows and the `(arbiter status failed)` degradation. The dialogs
cannot be driven this way: `tui debug` cannot run nested `tui run`, so
confirm/probe/switch flows are exercised under a pty by hand.
`scripts/console-check.sh` is the bash door to the check (`just test`, CI)
and skips with a message where nu is not installed. In CI,
`.github/actions/nu` puts a prebuilt nu 0.118.0 on PATH on all three OSes
first, so the check is real everywhere.
