#!/usr/bin/env nu
# mdrv-oc console on the Nushell TUI: the prompt queue, the quota board and
# the model arbiter.
#
#   mdrv-oc tui                # open the console (the binary embeds this script)
#   mdrv-oc tui extract        # write the script out to customize it
#   nu console.nu | get selected?.id   # run a copy directly, take the picked id
#
# Pages 1/2/3 or [ ]: arrows/hjkl move · tab aims the visible page's table ·
# / filter · r refresh · Enter return the highlighted row · q quit.
#   Queue    d cancel · f fire now · e edit text · +/- nudge 15m
#   Quota    the stored readings; the highlighted provider in detail
#   Arbiter  f down for N minutes · p down until a probe passes · c clear ·
#            o probe now (one real request) · s switch a session to it
#
# Requires Nushell 0.118 or newer (the `tui` command family, and a dialog
# opened from inside a key hook). Every action is a plain `mdrv-oc` CLI call —
# `mdrv-oc tui` exports $MDRV_OC_BIN pointing at its own executable, while a
# bare `nu console.nu` falls back to PATH. The daemon keeps running
# independently and picks up whatever the console changes.
#
# Inside a $"…" string a parenthesis may hold a variable on its own; a command
# call over a row's field (`(pct $w.used_pct)`) does not parse there. So
# anything computed goes into a `let` first.

# The `mdrv-oc` binary the actions call (see the header). Flags are passed
# as quoted strings — an unquoted `--json` would be parsed as a flag of this
# wrapper itself instead of riding through to the external command.
def cli [...rest] {
    run-external ($env.MDRV_OC_BIN? | default "mdrv-oc") ...$rest
}

# The CLI with its exit code kept instead of a throw, for calls whose failure
# is an answer (a probe that fails exits 4). A binary that cannot be run at
# all reads as exit code -1.
def cli-capture [...rest] {
    try { cli ...$rest | complete } catch { {exit_code: -1, stdout: "", stderr: ""} }
}

# The page the key belongs to. Binds are global: a key pressed on another
# page must do nothing, and a hook that returns nothing changes no list.
def on-page [state, page: int] {
    ($state.page? | default 0) == $page
}

# The id of the table the current page shows. Focus does not follow a page
# switch, so the arrows would keep moving the table of the page the console
# opened on — `tab` and the refresh hook both aim focus here instead.
def page-table [state] {
    match ($state.page? | default 0) {
        1 => "providers"
        2 => "arbiter"
        _ => "queue"
    }
}

# Focus the visible page's table when a hidden page's table still has it —
# the user cannot be doing anything deliberate with a table they cannot see.
# A focused search box or text field is left alone.
def aim-focus [state] {
    let want = (page-table $state)
    let focused = ($state.focused? | default "")
    if ($focused in ["queue" "providers" "arbiter"]) and ($focused != $want) {
        {action: focus, id: $want}
    } else {
        page-rows $state
    }
}

# What `tab` does: aim the visible page's table. Not the rows — a bind hook's
# `$state.page` lags behind the page the user just switched to, so the rows it
# would load here are the wrong page's. The refresh tick (1 s) brings them.
def aim-page [state] {
    {action: focus, id: (page-table $state)}
}

# The highlighted row of table `id` — `$state.selected` is not it on every
# layout, the table's own value is.
def highlighted [state, id: string] {
    try { $state.values | get $id | get row } catch { $state.selected }
}

# ---------------------------------------------------------------- dialogs --

# A key hook may open a `tui run --dialog` of its own (Nushell 0.118): the
# result record comes back into the hook and the main TUI carries on. Esc
# closes a dialog without an answer (its action is then "quit").
#
# Each `*-tree` def builds the widgets, so `tui debug` can drive a dialog
# headlessly; `ask-text`, `pick`, `confirm` and `notice` run one.

def ask-text-tree [question: string, value: string] {
    tui split --vertical --sizes [3 1fr] [
        (tui label --data $question)
        (tui textbox --id v --focus --value $value)
    ]
}

# One line of text, starting from `value`; null when cancelled.
def ask-text [question: string, value: string = ""] {
    let r = (ask-text-tree $question $value | tui run --dialog --size [72 9])
    if ($r.action? | default "") != "submit" { return null }
    $r.values.v? | default ($r.selected? | default null)
}

def pick-tree [question: string, items: list, display: closure, multi: bool] {
    # `tui select` takes no rest parameters, so `--multi` cannot be spread
    # in from a list — the two shapes are spelled out instead.
    if $multi {
        tui select --id c --focus --title $question --display $display --multi --data $items
    } else {
        tui select --id c --focus --title $question --display $display --data $items
    }
}

# One item of a titled list — or with `multi`, the checked ones — shown the
# way `display` says; null (or an empty list) when cancelled.
def pick [question: string, items: list, display: closure, multi: bool = false] {
    let none = if $multi { [] } else { null }
    if ($items | is-empty) { return $none }
    let r = (pick-tree $question $items $display $multi | tui run --dialog --size [78 12])
    if ($r.action? | default "") != "submit" { return $none }
    if $multi {
        $r.values.c.checked? | default $none
    } else {
        $r.values.c.row? | default ($r.selected? | default $none)
    }
}

def confirm [question: string] {
    let answer = (pick $question [Yes No] {|x| $x })
    $answer == "Yes"
}

def notice [title: string] {
    pick-tree $title [OK] {|x| $x } false | tui run --dialog --size [72 8] | ignore
}

# ------------------------------------------------------------------ text --

def ordinal [n: int] {
    if ($n mod 100) in 11..13 {
        $"($n)th"
    } else if ($n mod 10) == 1 {
        $"($n)st"
    } else if ($n mod 10) == 2 {
        $"($n)nd"
    } else if ($n mod 10) == 3 {
        $"($n)rd"
    } else {
        $"($n)th"
    }
}

# A percentage as written in the docs: `23` when whole, `2.3` otherwise.
def pct [x] {
    let tenths = ($x * 10 | math round)
    if ($tenths mod 10) == 0 { (($tenths / 10) | into string) } else { ($tenths / 10 | into string) }
}

# How long until an instant (epoch ms), as a phrase for a table: "now",
# "in 4h 4m", "in 30d 11h". An instant never reported reads as a dash.
def til [ms: any] {
    if $ms == null { return "—" }
    let mins = ((($ms * 1_000_000 | into datetime) - (date now)) / 1min | math floor)
    if $mins <= 0 {
        "now"
    } else if $mins < 60 {
        $"in ($mins)m"
    } else if $mins < 1440 {
        $"in ($mins // 60)h ($mins mod 60)m"
    } else {
        $"in ($mins // 1440)d (($mins mod 1440) // 60)h"
    }
}

# A number as people write it: `6000`, not `6000.0`.
def num [x] {
    let text = ($x | into string)
    if ($text | str ends-with ".0") { $text | str substring 0..<-2 } else { $text }
}

def stamp [ms: int] {
    $ms * 1_000_000 | into datetime | date to-timezone local | format date "%m-%d %H:%M"
}

# When a down mark ends. A probe hold stores "forever"; it reads as such.
def until-text [ms: int] {
    if $ms > 9_000_000_000_000 { "a probe passes" } else { stamp $ms }
}

# ----------------------------------------------------------------- queue --

# The whole queue as one table: pending first (in due order), then the
# most recent finished prompts. `text` rides along in every row so the
# preview pane can show the full prompt without another `mdrv-oc` call,
# and `prompt` is its first line for the table (the payload's `title` is
# the session's title, which repeats across rows of the same session).
export def rows [] {
    let data = (cli session prompt list "--json" | from json)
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
    let all = ($pending | append $recent)
    if ($all | is-empty) {
        # A non-empty list keeps the queue table focusable, so the keys work
        # on a fresh install too (see build).
        return [{
            state: "—"
            due: "—"
            due_ms: null
            id: "—"
            job: ""
            session: "—"
            prompt: "nothing scheduled"
            text: "Nothing is scheduled and nothing has run yet.

Schedule one with
  mdrv-oc session prompt --session <id> --at \"HH:MM\" <text>"
        }]
    }
    $all
}

# Cancel the highlighted prompt, then hand the fresh queue back so the
# table redraws without the row. Hook output is silenced (printing would
# draw over the screen) while failures still surface on the status bar.
# `job` carries the full id — the visible `id` column is a short prefix.
export def cancel [state] {
    let row = (highlighted $state "queue")
    if ($row.job? | default "") == "" { return null }
    cli session prompt cancel $row.job | ignore
    rows
}

# Move the highlighted prompt one second into the future — the daemon
# delivers it on its next tick. Works on pending and finished prompts.
export def fire-now [state] {
    let row = (highlighted $state "queue")
    if ($row.job? | default "") == "" { return null }
    cli session prompt edit $row.job "--in" 1s | ignore
    rows
}

# Shift the highlighted pending prompt by `minutes` (negative pulls it in).
export def nudge [state, minutes: int] {
    let row = (highlighted $state "queue")
    if ($row.job? | default "") == "" { return null }
    if ($row.due_ms? == null) {
        error make { msg: "finished prompts have no schedule to nudge" }
    }
    let due = ($row.due_ms * 1_000_000
        | into datetime
        | date to-timezone local)
    let at = (($due + ($minutes * 1min)) | format date '%Y-%m-%d %H:%M')
    cli session prompt edit $row.job "--at" $at | ignore
    rows
}

# Open the highlighted prompt's text in $env.EDITOR, then save it back.
export def edit-text [state] {
    let row = (highlighted $state "queue")
    if ($row.job? | default "") == "" { return null }
    let editor = ($env.VISUAL? | default ($env.EDITOR? | default ""))
    if ($editor | is-empty) {
        error make { msg: "set $env.EDITOR or $env.VISUAL to edit prompt text" }
    }
    let tmp = (mktemp)
    $row.text | save -f $tmp
    run-external $editor $tmp
    cli session prompt edit $row.job "--file" $tmp | ignore
    rm $tmp
    rows
}

# ----------------------------------------------------------------- quota --

# One status line of quota readings for the footer pane, e.g.
# `GLM 73.0% · Zaleris 0.1% · Kodo ✖ no credential …`. Read offline (the
# daemon refreshes the store on its own ticks); the line carries `· stale`
# itself once a reading ages past twice its interval. Failure of the CLI
# itself degrades to a short note instead of breaking the console.
export def quota-line [] {
    let out = (try {
        cli quota status "--offline" "--format" line | complete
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

# The full offline detail block for one provider — the Quota tab's preview.
export def quota-detail [provider: string] {
    let out = (try {
        cli quota status "--offline" "--format" detail $provider | complete
    } catch { {exit_code: -1, stdout: ""} })
    if ($out.stdout | is-empty) {
        $"no stored reading for ($provider) (rc ($out.exit_code))"
    } else {
        $out.stdout
    }
}

# One row per configured quota source for the Quota tab's table.
export def quota-rows [] {
    let out = (try { cli quota list "--json" | complete } catch { {exit_code: -1, stdout: ""} })
    let rows = (try {
        $out.stdout | from json | each {|p|
            {
                provider: $p.id
                label: $p.label
                kind: $p.kind
                interval: $"($p.interval_secs)s"
                warn: $"($p.warn_pct)%"
                stop: $"($p.stop_pct)%"
            }
        }
    } catch { [] })
    if ($rows | is-empty) {
        return [{
            provider: "(no sources)"
            label: "nothing configured"
            kind: ""
            interval: ""
            warn: ""
            stop: ""
        }]
    }
    $rows
}

# --------------------------------------------------------------- arbiter --

# The arbiter's standing as the daemon last worked it out — read offline, so
# a dead provider never holds the screen back. One call feeds the table, the
# policy lines and the preview alike. A CLI that refuses says why.
def arbiter-status [] {
    let out = (cli-capture "--json" "arbiter" "status" "--offline")
    if $out.exit_code != 0 {
        let why = (clip ($out.stderr | str trim) 160)
        error make { msg: $"mdrv-oc arbiter status exited ($out.exit_code): ($why)" }
    }
    $out.stdout | from json
}

# The first `n` characters of a text, for one line of a table.
def clip [text: string, n: int] {
    if ($text | str length) > $n { $text | str substring 0..<$n } else { $text }
}

def has-mark [record: record, key: string] {
    $record | columns | any {|k| $k == $key }
}

# What the provider is to the arbiter right now, in a few words.
def standing [status, c, down: bool] {
    let pick = ($status.decision.pick? | default null)
    let burning = ($c.burn? | default null)
    if $down {
        "down"
    } else if ($pick != null and $pick.provider == $c.provider) {
        "pick"
    } else if ($c.held? | default false) {
        "held out"
    } else if $burning != null {
        $"burning ($burning)"
    } else if ($c.short? | default false) {
        "runs dry soon"
    } else if ($c.eligible? | default false) {
        let place = (($c.rank? | default 0) + 1)
        let text = (ordinal $place)
        $"($text) choice"
    } else {
        $c.health? | default "?"
    }
}

def policy-line [status] {
    if not ($status.enabled? | default false) {
        "arbiter: disabled — set [arbiter] enabled = true to have anything switched"
    } else {
        let pick = ($status.decision.pick? | default null)
        let schedule = ($status.decision.schedule? | default "no schedule entry")
        let window = ($status.decision.window? | default "")
        let pick_text = if $pick == null {
            "nothing qualifies right now"
        } else {
            let target = $"($pick.switch_provider)/($pick.model)"
            $"pick ($target)"
        }
        $"($schedule) · ($window) · ($pick_text)"
    }
}

def defaults-line [status] {
    let patched = (($status.defaults? | default {}).patched? | default null)
    if $patched == null {
        "defaults: nothing patched — new sessions start on whatever OpenCode is set to"
    } else {
        let agents = ($patched.models | items {|agent, model|
            let short = ($model | split row "/" | last)
            $"($agent) → ($short)"
        } | str join " · ")
        let at = (stamp $patched.at_ms)
        $"defaults: ($agents) · patched ($at)"
    }
}

# One window line of the preview: what it may use, what is left, when it
# resets. A window over its limit is marked. Any figure a provider does not
# report is simply left out.
def window-line [w] {
    let mark = if ($w.ok? | default true) { "  " } else { "✗ " }
    let name = ($w.name | fill -w 8)
    let used = (pct $w.used_pct)
    let remaining = ($w.remaining? | default null)
    let left = if $remaining == null { "" } else {
        let limit = (num ($w.limit? | default "?"))
        let unit = ($w.unit? | default "")
        $" · (num $remaining) of ($limit) ($unit) left"
    }
    let max_pct = ($w.max_pct? | default null)
    let max = if $max_pct == null { "" } else {
        let cap = (pct $max_pct)
        $" · max ($cap)%"
    }
    let min_left = ($w.min_remaining? | default null)
    let min = if $min_left == null { "" } else { $" · min ($min_left)" }
    let resets = (til ($w.resets_at_ms? | default null))
    $"($mark)($name) ($used)% used($left)($max)($min) · resets ($resets)"
}

# The marks on a provider, each with what the daemon knows about it.
def arbiter-marks [status, c, down: bool] {
    mut out = []
    if $down {
        let mark = ($status.down | get $c.provider)
        let until = (until-text $mark.until_ms)
        let reason = ($mark.reason? | default "")
        $out = ($out | append [
            ""
            $"down    until ($until)"
            $"        ($reason)"
        ])
    }
    let probed = (try { $status.probe | get $c.provider } catch { null })
    if $probed != null {
        let at = (stamp $probed.last_at_ms)
        let how = if ($probed.ok? | default false) { "ok" } else { "fail" }
        let detail = ($probed.detail? | default "")
        let every = ($status.probe_interval_secs? | default 0)
        $out = ($out | append [
            $"probe   ($at) · ($how) ($detail) · every ($every)s"
        ])
    }
    if ($out | is-empty) { [] } else { $out | append [""] }
}

# The preview: one provider explained — its model and place in the order,
# every window with what it may use and when it resets, then the marks and
# reasons the decision recorded.
def arbiter-detail [status, c] {
    let id = $c.provider
    let down = (has-mark ($status.down? | default {}) $id)
    let state_text = (standing $status $c $down)
    let switch = ($c.switch_provider? | default "?")
    let model = ($c.model? | default "—")
    let rank = ($c.rank? | default null)
    let order = if $rank == null {
        "not in this order"
    } else {
        let place = ($rank + 1)
        let text = (ordinal $place)
        $"($text) in the order"
    }
    let schedule = ($status.decision.schedule? | default "none")
    let window = ($status.decision.window? | default "")
    let windows = ($c.windows? | default [] | each {|w| window-line $w })
    # The decision's own reasons, minus the ones the marks above already say.
    let reasons = ($c.reasons? | default [] | where {|r| not ($r | str starts-with "marked down") })
    let head = [
        $"($id) — ($state_text)"
        $"model   ($switch)/($model) · ($order)"
        $"entry   ($schedule) · ($window)"
        ""
        "windows"
    ]
    let tail = (arbiter-marks $status $c $down)
    | append (if ($reasons | is-empty) { [] } else { ["why"] | append ($reasons | each {|r| $"  · ($r)" }) })
    | append [""]
    let body = if ($windows | is-empty) { ["  none reported"] } else { $windows }
    $head | append $body | append $tail | str join (char nl)
}

# One row per provider, in schedule order. Everything the page shows rides
# along in the rows — `policy`, `defaults`, `sessions` for the header lines
# and actions — so one CLI call serves the whole page.
def arbiter-table [status] {
    let policy = (policy-line $status)
    let defaults = (defaults-line $status)
    let sessions = ($status.sessions? | default [])
    let enabled = ($status.enabled? | default false)
    let page = {
        policy: $policy
        defaults: $defaults
        sessions: $sessions
    }
    let candidates = ($status.decision.candidates? | default [])
    if ($candidates | is-empty) {
        let standing_text = if $enabled { "none configured" } else { "off" }
        return [($page | merge {
            provider: "(no providers)"
            health: ""
            standing: $standing_text
            use: ""
            model: ""
            target: ""
            text: $"($policy)\n($defaults)"
        })]
    }
    $candidates
    | each {|c|
        let down = (has-mark ($status.down? | default {}) $c.provider)
        let model = ($c.model? | default null)
        let health = if $down { "down" } else { $c.health? | default "?" }
        let standing_text = (standing $status $c $down)
        let use = ($c.windows? | default [] | each {|w|
            let used = (pct $w.used_pct)
            $"($w.name) ($used)%"
        } | str join " · ")
        let target = if $model == null { "" } else { $"($c.switch_provider)/($model)" }
        $page | merge {
            # `place` only orders the rows: in the schedule's order first, the
            # rest by name. It is gone before the table sees them.
            place: ($c.rank? | default 999)
            provider: $c.provider
            health: $health
            standing: $standing_text
            use: $use
            model: ($model | default "—")
            target: $target
            text: (arbiter-detail $status $c)
        }
    }
    | sort-by place provider
    | reject place
}

# Rows for the Arbiter page: the standing above, or the failure to read it.
export def arbiter-rows [] {
    let read = (try {
        {ok: true, status: (arbiter-status)}
    } catch { |err|
        {ok: false, why: ($err.msg | default "arbiter status failed")}
    })
    if not $read.ok {
        let why = ($read.why | default "arbiter status failed")
        return [{
            provider: "(arbiter status failed)"
            health: ""
            standing: "error"
            use: ""
            model: ""
            target: ""
            policy: (clip $"arbiter status failed: ($why)" 100)
            defaults: ""
            sessions: []
            text: $why
        }]
    }
    arbiter-table $read.status
}

# `f` — take the provider out for a while. The daemon puts it back when the
# time is up (or earlier, with `c`).
export def arbiter-fail [state] {
    let row = (highlighted $state "arbiter")
    let id = $row.provider
    let asked = (ask-text $"Mark ($id) down for how many minutes?" "60")
    if $asked == null { return arbiter-rows }
    let minutes = ($asked | str trim | into int)
    if $minutes <= 0 { error make { msg: "minutes must be a positive number" } }
    cli arbiter fail $id "--minutes" $minutes "--reason" "marked down from the console" | ignore
    arbiter-rows
}

# `p` — out until a real request succeeds. Needs `[arbiter]
# probe_interval_secs` set; the CLI says so when it is not.
export def arbiter-hold [state] {
    let row = (highlighted $state "arbiter")
    cli arbiter fail $row.provider "--probe" "--reason" "held from the console until a probe passes" | ignore
    arbiter-rows
}

# `c` — back in now, whatever put it out.
export def arbiter-clear [state] {
    let row = (highlighted $state "arbiter")
    cli arbiter fail $row.provider "--clear" | ignore
    arbiter-rows
}

# `o` — one minimal request to the provider, here and now; the answer shows
# in a dialog. It costs about a token, so it asks first. A failure anywhere
# in the flow says why on the status bar instead of dying silently.
export def arbiter-probe [state] {
    try { arbiter-probe-inner $state } catch {|err|
        error make { msg: $"probe failed: ($err.msg | default 'unknown error')" }
    }
}

def arbiter-probe-inner [state] {
    let row = (highlighted $state "arbiter")
    let id = $row.provider
    # No literal parentheses here: inside a $"…" string every (…) is a
    # command call — "(about 1 token)" would spawn an external `about`.
    let question = $"Send one real request to ($id)? — about one token"
    if not (confirm $question) {
        return arbiter-rows
    }
    let out = (cli-capture "--json" "arbiter" "probe" $id)
    let answer = (try { $out.stdout | from json } catch {
        {ok: false, detail: (if $out.exit_code == -1 { "mdrv-oc could not be run" } else { $"exit ($out.exit_code)" })}
    })
    let how = if ($answer.ok? | default false) { "ok" } else { "failed" }
    let detail = ($answer.detail? | default "")
    notice $"($id): probe ($how) ($detail)"
    arbiter-rows
}

# `s` — move one or more tracked sessions to the provider's model by hand.
export def arbiter-switch [state] {
    let row = (highlighted $state "arbiter")
    let id = $row.provider
    let target = $row.target
    if ($target | is-empty) {
        error make { msg: $"($id) has no model to switch to" }
    }
    let chosen = (pick $"Switch a session to ($target)" $row.sessions {|s|
        let short = ($s.id | str substring 4..15)
        $"($short)  ($s.model)"
    } true)
    if ($chosen | is-empty) { return arbiter-rows }
    $chosen | each {|s|
        cli arbiter switch "--to" $target "--session" $s.id | ignore
    }
    arbiter-rows
}

# The rows of the page on show — what the refresh hook hands back, and what
# a page's own keys hand back after acting.
export def page-rows [state] {
    match ($state.page? | default 0) {
        1 => { quota-rows }
        2 => { arbiter-rows }
        _ => { rows }
    }
}

# -------------------------------------------------------------- the tree --

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
# Three pages; keys 1/2/3 or `[`/`]` switch. Binds are global, so each one
# first checks that its page is on show. The header lines of the Arbiter
# page follow its table's highlighted row (`--from`): every row carries them.
# The page tree. `$in` carries the starting rows: focus is resolved when the
# tree is built, before the refresh hook's first run — a list with no rows
# has nothing to focus and the search box would take the keyboard.
export def build [] {
    $in | tui tab "Queue" [
            (tui split --vertical --sizes [1fr 2] [
                (tui split --sizes [65 1fr] [
                    # The table, not the search box, starts focused: keys are
                    # the console's until `/` is pressed.
                    (tui table --id queue --focus --columns [due id prompt])
                    (tui preview {|row| try { $row.text } catch { "" } })
                  ])
                (tui split --vertical [
                    (tui label --data "d cancel · f fire now · e edit text · +/- nudge 15m")
                    (tui label --id quota (quota-line))
                  ])
              ])
        ]
    | tui tab "Quota" [
            (tui split --sizes [38 1fr] [
                (tui table --id providers --columns [provider label kind interval warn stop])
                (tui preview {|row| try { quota-detail $row.provider } catch { "" } })
              ])
        ]
    | tui tab "Arbiter" [
            (tui split --vertical --sizes [3 1fr] [
                (tui split --vertical [
                    (tui label --from arbiter {|row| try { $row.policy } catch { "" } })
                    (tui label --from arbiter {|row| try { $row.defaults } catch { "" } })
                    (tui label --data "f down for N min · p down until a probe passes · c clear · o probe now · s switch a session")
                  ])
                (tui split --sizes [62 1fr] [
                    (tui table --id arbiter --columns [provider health standing use])
                    (tui preview {|row| try { $row.text } catch { "" } })
                  ])
              ])
        ]
    | tui search --bind /
    | tui bind d {|state| if (on-page $state 0) { cancel $state } }
    | tui bind f {|state|
        if (on-page $state 2) { arbiter-fail $state } else { fire-now $state }
    }
    | tui bind e {|state| if (on-page $state 0) { edit-text $state } }
    | tui bind "+" {|state| if (on-page $state 0) { nudge $state 15 } }
    | tui bind "=" {|state| if (on-page $state 0) { nudge $state 15 } }
    | tui bind "-" {|state| if (on-page $state 0) { nudge $state (-15) } }
    | tui bind p {|state| if (on-page $state 2) { arbiter-hold $state } }
    | tui bind c {|state| if (on-page $state 2) { arbiter-clear $state } }
    | tui bind o {|state| if (on-page $state 2) { arbiter-probe $state } }
    | tui bind s {|state| if (on-page $state 2) { arbiter-switch $state } }
    | tui bind r {|state| page-rows $state }
    | tui bind ctrl+r {|state| page-rows $state }
    | tui bind tab {|state| aim-page $state }
    # Enter on a focused table submits the whole console — not what a
    # dashboard should do, so the key does nothing while a page's table has
    # the focus. Scoped with `--when`: a dialog's own Enter must keep working
    # (an outer bind swallows it otherwise), and dialogs focus their select.
    | tui bind enter --when queue {|state| null }
    | tui bind enter --when providers {|state| null }
    | tui bind enter --when arbiter {|state| null }
    | tui label --status "1 Queue  2 Quota  3 Arbiter · / filter · tab aim · r refresh · q quit"
}

def main [] {
    # The rows go in before the tree is built — focus is resolved at
    # construction time (see build); the hook only refreshes from then on.
    rows | build | tui run --refresh 1sec {|state| aim-focus $state }
}
