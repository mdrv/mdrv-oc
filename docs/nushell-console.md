# Prompt-queue console (Nushell TUI)

`nu/console.nu` is the terminal console for the prompt queue. It is a plain
Nushell script on top of the `tui` command family (Nushell 0.117+), so the
binary ships no UI code at all — the console is one file you can read, edit,
or copy into your own config.

## Requirements

- Nushell **0.117 or newer** (`tui` builders, `tui run`, `tui debug`).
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
mdrv-oc tui extract             # write the script out to customize it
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
arrows / hjkl      move            d          cancel
e                  edit in $EDITOR + / -      nudge due ±15 minutes
f                  fire now        /          filter (search box, Esc leaves)
r                  refresh now     Enter      return the selected row
q / ctrl+c         quit
```

The table refreshes itself every 5 seconds. `f` moves the highlighted prompt
one second into the future (`session prompt edit --in 1s`), so the daemon
delivers it on its next tick; it works on delivered and failed prompts too,
which makes `f` the requeue button. `e` opens the prompt's text in
`$env.VISUAL` or `$env.EDITOR` and saves it back with
`session prompt edit --file`; without an editor configured it shows an
error on the status bar. `+` and `-` shift a pending prompt by 15 minutes
(they resolve the current due time from the queue, so they can be repeated). A failed action (say, cancelling a prompt
that was just delivered) shows up as `error: …` on the status bar and the
console stays open.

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
- **Editing** reuses the same CLI: `e` writes the row's `text` to a temp
  file, runs `$env.VISUAL`/`$env.EDITOR` on it (`run-external`), and saves
  with `edit --file`; `+`/`-` recompute the absolute due time from the row's
  `due_ms` (`into datetime` reads epoch **nanoseconds**, so multiply by
  1e6; `date to-timezone local` keeps the console honest across zones) and
  pass `--at`, which is minute-precision.
- **Filtering** is `tui search --bind /`, scoped to the whole canvas.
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

The gate's own check is `scripts/console-check.nu`: it `use`s the script,
builds the tree and insists the quota pane is in it. It is pure nu, so on
Windows it runs as `nu scripts/console-check.nu`; `scripts/console-check.sh`
is the bash door to it (`just test`, CI) and skips with a message where nu is
not installed. In CI, `.github/actions/nu` puts a prebuilt nu 0.118.0 on
PATH on all three OSes first, so the check is real everywhere.
