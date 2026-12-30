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
            due_ms: $r.due_ms,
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
            due_ms: null,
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

# Shift the highlighted pending prompt by `minutes` (negative pulls it in).
export def nudge [state, minutes: int] {
    let row = $state.selected
    if ($row.due_ms? == null) {
        error make { msg: "finished prompts have no schedule to nudge" }
    }
    let due = ($row.due_ms * 1_000_000
        | into datetime
        | date to-timezone local)
    let at = (($due + ($minutes * 1min)) | format date '%Y-%m-%d %H:%M')
    ^mdrv-oc session prompt edit $row.job --at $at | ignore
    rows
}

# Open the highlighted prompt's text in $env.EDITOR, then save it back.
export def edit-text [state] {
    let row = $state.selected
    let editor = ($env.VISUAL? | default ($env.EDITOR? | default ""))
    if ($editor | is-empty) {
        error make { msg: "set $env.EDITOR or $env.VISUAL to edit prompt text" }
    }
    let tmp = (mktemp)
    $row.text | save -f $tmp
    run-external $editor $tmp
    ^mdrv-oc session prompt edit $row.job --file $tmp | ignore
    rm $tmp
    rows
}

# One status line of quota readings for the footer pane, e.g.
# `GLM 73.0% · Zaleris 0.1% · Kodo ✖ no credential …`. Read offline (the
# daemon refreshes the store on its own ticks); the line carries `· stale`
# itself once a reading ages past twice its interval. Failure of the CLI
# itself degrades to a short note instead of breaking the console.
export def quota-line [] {
    let out = (try {
        ^mdrv-oc quota status --offline --format line | complete
    } catch { {exit_code: -1, stdout: ""} })
    let text = ($out.stdout | lines | str join " · " | str trim)
    if ($text | is-empty) {
        if ($out.exit_code == -1) { "quota: mdrv-oc not on PATH" } else {
            # `exit` is a Nushell command, so an `(exit …)` placeholder inside
            # a $"…" string would *quit the shell* — keep the word outside the
            # parens; they may only hold an expression.
            $"quota: unavailable, rc ($out.exit_code)"
        }
    } else { $text }
}

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
export def build [] {
    rows
    | tui split --vertical --sizes [1fr 1] [
        (tui split --sizes [65 1fr] [
            (tui table --id queue --columns [due id prompt])
            (tui preview {|row| $row.text })
          ])
        (tui label --id quota (quota-line))
      ]
    | tui search --bind /
    | tui bind d {|state| cancel $state }
    | tui bind f {|state| fire-now $state }
    | tui bind e {|state| edit-text $state }
    | tui bind "+" {|state| nudge $state 15 }
    | tui bind "=" {|state| nudge $state 15 }
    | tui bind "-" {|state| nudge $state (-15) }
    | tui bind r {|state| rows }
    | tui bind ctrl+r {|state| rows }
    | tui label --status "d cancel  f fire now  e edit  +/- nudge 15m  / filter  r refresh  Enter pick  q quit"
}

def main [] {
    build | tui run --refresh 5sec {|state| rows }
}
