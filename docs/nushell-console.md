# Prompt-queue console (Nushell TUI)

`nu/console.nu` is the terminal console for the prompt queue. It is a plain
Nushell script on top of the `tui` command family (Nushell 0.117+), so the
binary ships no UI code at all — the console is one file you can read, edit,
or copy into your own config.

## Requirements

- Nushell **0.117 or newer** (`tui` builders, `tui run`, `tui debug`).
- `mdrv-oc` on `PATH` — every action is a plain CLI call, so the console and
  the daemon stay independent: the daemon delivers whatever the console
  schedules, changed live or hours ago.

## Run it

```nu
nu nu/console.nu                # open the console
nu nu/console.nu | get selected?.id   # …or take the picked prompt's id
```

```
arrows / hjkl      move            /          filter (search box, Esc leaves)
d                  cancel          r          refresh now
f                  fire now        Enter      return the selected row
q / ctrl+c         quit
```

The table refreshes itself every 5 seconds. `f` moves the highlighted prompt
one second into the future (`session prompt edit --in 1s`), so the daemon
delivers it on its next tick; it works on delivered and failed prompts too,
which makes `f` the requeue button. A failed action (say, cancelling a prompt
that was just delivered) shows up as `error: …` on the status bar and the
console stays open.

## How it fits together

- **Rows** come from `mdrv-oc session prompt list --json`, pending first, then
  the 20 most recent finished prompts. Each row keeps the full prompt `text`,
  so the preview pane shows it without another CLI call; the visible `id` is
  a short prefix, while the row record carries the full id in `job`.
- **Actions** are `session prompt cancel` and `session prompt edit`, bound
  with `tui bind`. Hooks silence the CLI's stdout (printing would draw over
  the screen) and return the fresh rows, which redraws the table in place.
- **Filtering** is `tui search --bind /`, scoped to the whole canvas.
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
