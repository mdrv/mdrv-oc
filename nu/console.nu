#!/usr/bin/env nu
# mdrv-oc prompt-queue console on the Nushell TUI.
#
#   nu console.nu              # open the console
#   nu console.nu | get selected?.id   # take the picked prompt's id instead
#
# Keys: arrows/hjkl move · d cancel · f fire now · / filter ·
#       r refresh · Enter return the selected row · q quit.
#
# Requires Nushell 0.117 or newer (the `tui` command family). Every action
# is a plain `mdrv-oc` CLI call, so `mdrv-oc` must be on PATH; the daemon
# keeps running independently and picks up whatever the console changes.

# The whole queue as one table: pending first (in due order), then the
# most recent finished prompts. `text` rides along in every row so the
# preview pane can show the full prompt without another `mdrv-oc` call,
# and `prompt` is its first line for the table (the payload's `title` is
# the session's title, which repeats across rows of the same session).
export def rows [] {
    let data = (^mdrv-oc session prompt list --json | from json)
    let pending = ($data.pending | each {|r|
        {
            state: "pending",
            due: ($r.due | str substring 5..),
            id: ($r.id | str substring 4..11),
            job: $r.id,
            session: $r.session,
            prompt: ($r.text | lines | first | str substring 0..47),
            text: $r.text,
        }
    })
    let recent = ($data.recent | each {|r|
        {
            state: ($r.state | into string),
            # No due date any more — the finished state takes its slot.
            due: ($r.state | into string),
            id: ($r.id | str substring 4..11),
            job: $r.id,
            session: $r.session,
            prompt: ($r.text | lines | first | str substring 0..47),
            text: $r.text,
        }
    })
    $pending | append $recent
}

# Cancel the highlighted prompt, then hand the fresh queue back so the
# table redraws without the row. Hook output is silenced (printing would
# draw over the screen) while failures still surface on the status bar.
# `job` carries the full id — the visible `id` column is a short prefix.
export def cancel [state] {
    ^mdrv-oc session prompt cancel $state.selected.job | ignore
    rows
}

# Move the highlighted prompt one second into the future — the daemon
# delivers it on its next tick. Works on pending and finished prompts.
export def fire-now [state] {
    ^mdrv-oc session prompt edit $state.selected.job --in 1s | ignore
    rows
}

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
export def build [] {
    rows
    | tui split --sizes [65 1fr] [
        (tui table --id queue --columns [due id prompt])
        (tui preview {|row| $row.text })
      ]
    | tui search --bind /
    | tui bind d {|state| cancel $state }
    | tui bind f {|state| fire-now $state }
    | tui bind r {|state| rows }
    | tui bind ctrl+r {|state| rows }
    | tui label --status "d cancel  f fire now  / filter  r refresh  Enter pick  q quit"
}

def main [] {
    build | tui run --refresh 5sec {|state| rows }
}
