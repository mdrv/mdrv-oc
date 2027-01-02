#!/usr/bin/env nu
# mdrv-oc console on the Nushell TUI: the prompt queue, the quota board and
# the model arbiter.
#
#   mdrv-oc tui                # open the console (the binary embeds this script)
#   mdrv-oc tui extract        # write the script out to customize it
#   nu console.nu | get selected?.id   # run a copy directly, take the picked id
#
# Pages 1/2/3/4 or [ ]: arrows/hjkl move · tab aims the visible page's table ·
# / filter · r refresh · q quit. Enter only submits dialogs — on a page's
# table it does nothing.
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

# The page a key belongs to. Binds are global: a key pressed on another page
# must do nothing, and a hook that returns nothing changes no list.
#
# A bind hook's `$state.page` never updates on nu 0.118 — it stays at the
# page the console opened on, even after built-in page switches and refresh
# ticks (verified under a pty). The refresh hook, whose state IS current,
# therefore publishes the page to a per-instance file, and binds read it:
# `seen-page` is at most one tick behind what is on screen.
def on-page [state, page: int] {
    ($state.page? | default 0) == $page
}

def page-file [] {
    # $nu.temp-path does not exist on nu 0.118 — the cache dir plus the
    # console's own pid keeps instances from reading each other's page.
    $"($nu.cache-dir)/mdrv-oc-console-page-($nu.pid)"
}

def seen-page [] {
    # `open` alone would hand an extensionless file to an external opener —
    # raw text only.
    try { open --raw (page-file) | into int } catch { 0 }
}

# The id of the table the current page shows. Focus does not follow a page
# switch, so the arrows would keep moving the table of the page the console
# opened on — `tab` and the refresh hook both aim focus here instead.
def page-table [state] {
    match ($state.page? | default 0) {
        1 => "providers"
        2 => "arbiter"
        3 => "schedule"
        _ => "queue"
    }
}

# Focus the visible page's table when a hidden page's table still has it —
# the user cannot be doing anything deliberate with a table they cannot see.
# A focused search box or text field is left alone.
def aim-focus [state] {
    # Publish the current page for the binds (their own state is stale).
    let published = (try { $state.page? | default 0 | save -f (page-file) } catch { null })
    let want = (page-table $state)
    let focused = ($state.focused? | default "")
    if ($focused in ["queue" "providers" "arbiter" "schedule"]) and ($focused != $want) {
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

# ------------------------------------------------------------ settings (M2) --
# The settings editor: it edits a DRAFT of the config in a temp dir and lands
# the whole file with `config apply --file DRAFT --base BASE`, which re-parses
# and re-validates the document before touching the real one and keeps the
# previous file as config.toml.bak. Nothing here writes the live file, and no
# dialog ever names a key without saying what the key means.

# The live config path, straight from the binary that opened the console.
def settings-config-path [] {
    let out = (cli-capture "config" "path")
    if $out.exit_code != 0 { error make {msg: "config path failed — is mdrv-oc working?"} }
    ($out.stdout | str trim)
}

def cfg-get [doc: any, path: string, default: any] {
    # `get "a.b"` is a literal single-column lookup on nu 0.118 — split the
    # dotted path and walk it one segment at a time. (reduce --fold's closure
    # binds its parameters the other way round, hence the plain loop.)
    mut cur = $doc
    for p in ($path | split row ".") {
        $cur = (try { $cur | get $p } catch { return $default })
    }
    $cur
}

# Set one dotted path. A key that is present but empty is not the same as one
# that is absent — `timezone = ""` does not mean "the system's zone" — so
# clearing a leaf is its own verb below.
export def cfg-set [doc: any, path: string, val: any] {
    # Numeric segments address list positions ("arbiter.schedule.0.from");
    # everything else is a record key. A missing middle segment becomes a
    # placeholder shaped for the next one.
    let parts = ($path | split row ".")
    let head = ($parts | first)
    let num = ($head =~ '^[0-9]+$')
    if ($parts | length) == 1 {
        if $num {
            return ($doc | upsert ($head | into int) $val)
        }
        return ($doc | upsert $head $val)
    }
    let rest = ($parts | skip 1 | str join ".")
    let next = ($parts | get 1)
    let empty = (if ($next =~ '^[0-9]+$') { [] } else { {} })
    let sub = (try {
        if $num { $doc | get ($head | into int) } else { $doc | get $head }
    } catch { $empty } | default $empty)
    if $num {
        $doc | upsert ($head | into int) (cfg-set $sub $rest $val)
    } else {
        $doc | upsert $head (cfg-set $sub $rest $val)
    }
}

export def cfg-del [doc: any, path: string] {
    let parts = ($path | split row ".")
    let head = ($parts | first)
    let num = ($head =~ '^[0-9]+$')
    if ($parts | length) == 1 {
        if $num {
            return (try { $doc | reject ($head | into int) } catch { $doc })
        }
        return (try { $doc | reject $head } catch { $doc })
    }
    let sub = (try {
        if $num { $doc | get ($head | into int) } else { $doc | get $head }
    } catch { return $doc })
    let new_sub = (cfg-del $sub ($parts | skip 1 | str join "."))
    if $num {
        $doc | upsert ($head | into int) $new_sub
    } else {
        $doc | upsert $head $new_sub
    }
}

# Lists of tables (models, schedule entries, thresholds) are addressed by one
# identifying field instead of a dotted path; these return indexes and lists.
def list-with [rows: list, key: string, val: any] {
    let hits = ($rows | enumerate | where {|e| (try { $e.item | get $key } catch { null }) == $val })
    if ($hits | is-empty) { null } else { $hits | first | get index }
}

def list-replace [rows: list, key: string, val: any, patch: record] {
    let at = (list-with $rows $key $val)
    if $at == null { return $rows }
    $rows | update $at {|row| $row | merge $patch }
}

def list-remove [rows: list, key: string, val: any] {
    let at = (list-with $rows $key $val)
    if $at == null { return $rows }
    $rows | reject $at
}

def as-int [text] { try { $text | into int } catch { null } }
def as-num [text] { try { $text | into float } catch { null } }

# HH:MM, hour up to 24 (`to` may be 24:00 — the day wraps past midnight).
def as-hhmm [text] {
    let parts = ($text | split row ":")
    if ($parts | length) != 2 { return null }
    let h = (as-int ($parts | first))
    let m = (as-int ($parts | last))
    if $h == null or $m == null { return null }
    if $h < 0 or $h > 24 or $m < 0 or $m > 59 { return null }
    ($text | str trim)
}

# One text leaf. Empty input cancels; `blank_clears` makes an empty answer
# remove the key instead.
def settings-text [
    doc, path: string, title: string, help: string, current: string,
    parse: closure, blank_clears: bool,
] {
    let answer = (ask-text $"($title) — ($help)  [current: ($current)]" $current)
    if $answer == null { return {doc: $doc, changed: false} }
    if ($answer | str trim) == "" {
        if not $blank_clears { return {doc: $doc, changed: false} }
        return {doc: (cfg-del $doc $path), changed: true}
    }
    let val = (do $parse ($answer | str trim))
    if $val == null {
        notice $"not a valid value: ($answer)"
        return {doc: $doc, changed: false}
    }
    {doc: (cfg-set $doc $path $val), changed: true}
}

def settings-int [doc, path: string, title: string, help: string] {
    settings-text $doc $path $title $help (cfg-get $doc $path "-" | into string) {|x| as-int $x } false
}

def settings-num [doc, path: string, title: string, help: string] {
    settings-text $doc $path $title $help (cfg-get $doc $path "-" | into string) {|x| as-num $x } false
}

# One Yes/No leaf: Yes sets `true` (or removes the key when that means on),
# No clears it. `absent means on` stays invisible to the user — the question
# carries the current value instead.
# A boolean key. `raw` is the stored value (null when the key is absent) and
# `on_absent` says absence means on — provider and probe switches work that
# way, so "no" there must write `false`, not delete the key (deleting keeps
# the default on).
def settings-bool [doc, path: string, title: string, raw: any, on_absent: bool] {
    let on = (if $raw == null { $on_absent } else { $raw })
    let present = ($raw != null)
    let shown = (if $present { $"($raw)" } else { $"($on) — the default" })
    if (confirm $"($title) — currently ($shown)") {
        let noop = (if $on_absent { not $present } else { $present and $raw })
        if $noop { return {doc: $doc, changed: false} }
        if $on_absent {
            return {doc: (cfg-del $doc $path), changed: true}
        }
        return {doc: (cfg-set $doc $path true), changed: true}
    }
    let noop = (if $on_absent { $present and (not $raw) } else { not $present })
    if $noop { return {doc: $doc, changed: false} }
    if $on_absent {
        return {doc: (cfg-set $doc $path false), changed: true}
    }
    {doc: (cfg-del $doc $path), changed: true}
}

# One choice leaf; the answer "remove" unsets the key so the built-in
# default applies again.
def settings-choice [doc, path: string, title: string, choices: list, current: string] {
    let chosen = (pick $"($title) — currently ($current)" $choices {|x| $x })
    if $chosen == null { return {doc: $doc, changed: false} }
    if $chosen == $current { return {doc: $doc, changed: false} }
    if $chosen == "remove" {
        return {doc: (cfg-del $doc $path), changed: true}
    }
    {doc: (cfg-set $doc $path $chosen), changed: true}
}

# The `[arbiter]` table's own knobs.
def settings-defaults [] {
    # The binary's own defaults (`config defaults -j`), so the editor's shown
    # values cannot drift from what the daemon does when a key is absent. An
    # empty record on failure falls back to the literals below.
    let out = (cli-capture "--json" "config" "defaults")
    if $out.exit_code == 0 {
        try { $out.stdout | from json } catch { {} }
    } else {
        {}
    }
}

def settings-view [doc: any, defaults: any] {
    # For display only: the doc wins, the defaults fill the gaps.
    let arb = (($defaults.arbiter? | default {}) | merge ($doc.arbiter? | default {}))
    $doc | upsert arbiter $arb
}

def settings-general [doc, defaults] {
    mut d = $doc
    loop {
        let view = (settings-view $d $defaults)
        let on = (cfg-get $view "arbiter.enabled" false)
        let zone = (cfg-get $view "arbiter.timezone" "unset")
        let agents = (cfg-get $view "arbiter.agents" [] | str join ", ")
        let cooldown = (cfg-get $view "arbiter.manual_cooldown_secs" 1800)
        let stay = (cfg-get $view "arbiter.min_stay_secs" 600)
        let resume = (cfg-get $view "arbiter.resume_pct" 80.0)
        let maxpct = (cfg-get $view "arbiter.default_max_pct" 95.0)
        let eta = (cfg-get $view "arbiter.min_eta_minutes" 10.0)
        let probe = (cfg-get $view "arbiter.probe_interval_secs" 0)
        let items = [
            {label: $"enabled — the arbiter steers at all  [currently ($on)]", action: "enabled"}
            {label: $"timezone — IANA name; unset means the system's zone  [currently ($zone)]", action: "timezone"}
            {label: $"agents — OpenCode agents the defaults are patched for  [currently ($agents)]", action: "agents"}
            {label: $"manual_cooldown_secs — a hand-picked session is respected this long  [currently ($cooldown)]", action: "cooldown"}
            {label: $"min_stay_secs — the shortest stay after a steer  [currently ($stay)]", action: "stay"}
            {label: $"resume_pct — a held-out provider comes back under this percent used  [currently ($resume)]", action: "resume"}
            {label: $"default_max_pct — a window counts as spent above this percent  [currently ($maxpct)]", action: "maxpct"}
            {label: $"min_eta_minutes — runs-dry-soon means within this many minutes  [currently ($eta)]", action: "eta"}
            {label: $"probe_interval_secs — test a held-down provider every N seconds, 0 = off  [currently ($probe)]", action: "probe_secs"}
            {label: "back", action: null}
        ]
        let choice = (pick "Arbiter settings — the knobs" $items {|x| $x.label })
        if $choice == null { return $d }
        let act = ($choice.action? | default "back")
        if $act == "back" { return $d }
        let r = (match $act {
            "enabled" => { settings-bool $d "arbiter.enabled" "The arbiter steers at all" (cfg-get $d "arbiter.enabled" null) false }
            "timezone" => { settings-text $d "arbiter.timezone" "Timezone" "an IANA name such as Asia/Jakarta; empty clears it" (cfg-get $d "arbiter.timezone" "") {|x| $x } true }
            "agents" => { settings-agents $d $view }
            "cooldown" => { settings-int $d "arbiter.manual_cooldown_secs" "Respect hand-picked sessions for" "seconds, at least 1" }
            "stay" => { settings-int $d "arbiter.min_stay_secs" "Shortest stay after a steer" "seconds, at least 1" }
            "resume" => { settings-num $d "arbiter.resume_pct" "A held-out provider returns under" "percent used, 0–100" }
            "maxpct" => { settings-num $d "arbiter.default_max_pct" "A window counts as spent above" "percent used, 0–100" }
            "eta" => { settings-num $d "arbiter.min_eta_minutes" "Runs-dry-soon means within" "minutes, 0 or more" }
            "probe_secs" => { settings-int $d "arbiter.probe_interval_secs" "Test a held-down provider every" "seconds; 0 = off, otherwise at least 5" }
            _ => { {doc: $d, changed: false} }
        })
        $d = $r.doc
    }
}

def settings-agents [doc, view] {
    let current = (cfg-get $view "arbiter.agents" [] | str join ", ")
    let answer = (ask-text $"Agents the defaults are patched for — comma-separated  [current: ($current)]" $current)
    if $answer == null { return {doc: $doc, changed: false} }
    let vals = ($answer | str trim | split row "," | each {|x| $x | str trim } | where {|x| $x != "" })
    if ($vals | is-empty) { return {doc: $doc, changed: false} }
    {doc: (cfg-set $doc "arbiter.agents" $vals), changed: true}
}

# ---------------------------------------------------------------- providers --

def settings-providers [doc] {
    mut d = $doc
    loop {
        let ids = (cfg-get $d "arbiter.providers" {} | columns | sort)
        if ($ids | is-empty) {
            notice "no [arbiter.providers.<id>] entries to edit"
            return $d
        }
        let choice = (pick "Which provider?" ($ids | append "(back)") {|x| $x })
        if $choice == null or $choice == "(back)" { return $d }
        $d = (settings-provider-menu $d $choice)
    }
}

def settings-provider-menu [doc, id: string] {
    mut d = $doc
    let base = $"arbiter.providers.($id)"
    loop {
        let en = (cfg-get $d $"($base).enabled" null)
        let shown_en = (if $en == null { "default (on)" } else if $en { "on" } else { "off" })
        let sw = (cfg-get $d $"($base).switch_provider" "unset")
        let n_models = (cfg-get $d $"($base).models" [] | length)
        let n_windows = (cfg-get $d $"($base).windows" {} | columns | length)
        let has_burn = (cfg-get $d $"($base).burn" null) != null
        let has_probe = (cfg-get $d $"($base).probe" null) != null
        let burn_shown = (if $has_burn { "set" } else { "unset" })
        let probe_shown = (if $has_probe { "set" } else { "unset" })
        let items = [
            {label: $"enabled — does this provider participate at all  [currently ($shown_en)]", action: "enabled"}
            {label: $"switch_provider — the OpenCode provider id its models live under  [currently ($sw)]", action: "switch"}
            {label: $"models — allowlist and tiers  [currently ($n_models)]", action: "models"}
            {label: $"windows — per-window spend limits  [currently ($n_windows)]", action: "windows"}
            {label: $"burn — use a window down before it resets  [currently ($burn_shown)]", action: "burn"}
            {label: $"probe — how recovery is proven  [currently ($probe_shown)]", action: "probe"}
            {label: "remove this provider", action: "remove"}
            {label: "back", action: null}
        ]
        let choice = (pick $"Provider ($id)" $items {|x| $x.label })
        if $choice == null { return $d }
        let action = ($choice.action? | default null)
        if $action == null { return $d }
        if $action == "remove" {
            if (confirm $"Remove [arbiter.providers.($id)] entirely?") {
                return (cfg-del $d $"arbiter.providers.($id)")
            }
        } else {
            let r = (match $action {
                "enabled" => { settings-bool $d $"($base).enabled" "This provider participates" (cfg-get $d $"($base).enabled" null) true }
                "switch" => { settings-text $d $"($base).switch_provider" "Switch provider" "an OpenCode provider id; empty clears it" (cfg-get $d $"($base).switch_provider" "") {|x| $x } true }
                "models" => { {doc: (settings-models $d $id), changed: false} }
                "windows" => { {doc: (settings-windows $d $id), changed: false} }
                "burn" => { {doc: (settings-burn $d $id), changed: false} }
                "probe" => { {doc: (settings-probe $d $id), changed: false} }
                _ => { {doc: $d, changed: false} }
            })
            $d = $r.doc
        }
    }
}

def settings-models [doc, id: string] {
    mut d = $doc
    let base = $"arbiter.providers.($id).models"
    loop {
        let models = (cfg-get $d $base [])
        let items = ($models | each {|m|
            let tier = (if ($m.tier? | default "default") == "flagship" { "flagship tier" } else { "default tier" })
            {label: $"($m.id) — ($tier)", id: $m.id}
        })
        let items = ($items | append {label: "add a model", id: null} | append {label: "back", id: "(back)"})
        let choice = (pick $"Models of ($id)" $items {|x| $x.label })
        let cid = (try { $choice.id } catch { "(back)" })
        if $cid == "(back)" { return $d }
        if $cid == null {
            let answer = (ask-text "New model id — the id under the switch provider")
            if $answer == null or ($answer | str trim) == "" { continue }
            let tier = (pick "Tier?" ["default" "flagship"] {|x| $x })
            if $tier == null { continue }
            let updated = ((cfg-get $d $base []) | append {id: ($answer | str trim), tier: $tier})
            $d = (cfg-set $d $base $updated)
        } else {
            let m = (cfg-get $d $base [] | where {|x| $x.id == $cid } | first)
            let tier = ($m.tier? | default "default")
            let what = (pick $"Model ($cid) — currently ($tier) tier" ["change tier" "remove this model" "(back)"] {|x| $x })
            if $what == "change tier" {
                let tier = (pick "Tier?" ["default" "flagship"] {|x| $x })
                if $tier != null and $tier != ($m.tier? | default "default") {
                    let updated = (list-replace (cfg-get $d $base []) "id" $cid {tier: $tier})
                    $d = (cfg-set $d $base $updated)
                }
            } else if $what == "remove this model" {
                if (confirm $"Remove model ($cid)?") {
                    let updated = (list-remove (cfg-get $d $base []) "id" $cid)
                    $d = (cfg-set $d $base $updated)
                }
            }
        }
    }
}

def settings-windows [doc, id: string] {
    mut d = $doc
    let base = $"arbiter.providers.($id).windows"
    loop {
        let names = (cfg-get $d $base {} | columns | sort)
        let choice = (pick $"Windows of ($id)" ($names | append "add a window" | append "(back)") {|x| $x })
        if $choice == null or $choice == "(back)" { return $d }
        if $choice == "add a window" {
            let name = (ask-text "New window name — as the quota source reports it, e.g. 5h")
            if $name == null or ($name | str trim) == "" { continue }
            let answer = (ask-text $"Spent limit for the ($name) window — percent used, 0–100")
            let maxpct = (as-num ($answer | default "" | str trim))
            if $maxpct == null { continue }
            $d = (cfg-set $d $"($base).($name | str trim)" {max_pct: $maxpct})
        } else {
            let wbase = $"($base).($choice)"
            let what = (pick $"Window ($choice) of ($id)" [
                "max_pct — count the window spent above this percent used"
                "min_remaining — or when less than this is left, such as 0.50 usd"
                "measure — what min_remaining counts: auto, pct or remaining"
                "remove this window"
                "(back)"
            ] {|x| $x })
            if $what == null or $what == "(back)" { continue }
            if $what =~ '^max_pct' {
                let r = (settings-num $d $"($wbase).max_pct" "Spent limit" "percent used, 0–100")
                $d = $r.doc
            } else if $what =~ '^min_remaining' {
                let r = (settings-text $d $"($wbase).min_remaining" "Runs dry at" "an amount such as 0.50 usd; empty clears it" (cfg-get $d $"($wbase).min_remaining" "") {|x| $x } true)
                $d = $r.doc
            } else if $what =~ '^measure' {
                let r = (settings-choice $d $"($wbase).measure" "What min_remaining counts" ["auto" "pct" "remaining" "remove"] (cfg-get $d $"($wbase).measure" "auto"))
                $d = $r.doc
            } else {
                if (confirm $"Remove window ($choice)?") {
                    $d = (cfg-del $d $wbase)
                }
            }
        }
    }
}

def settings-burn [doc, id: string] {
    mut d = $doc
    let base = $"arbiter.providers.($id).burn"
    let windows = (cfg-get $doc $"arbiter.providers.($id).windows" {} | columns | sort)
    let rule = (cfg-get $d $base null)
    if $rule == null {
        let items = ["add a burn rule — use the window down before it resets" "(back)"]
        let what = (pick $"Burn rule of ($id) — none yet" $items {|x| $x })
        if $what != "add a burn rule — use the window down before it resets" { return $d }
        if ($windows | is-empty) {
            notice $"($id) has no windows — a burn rule needs one"
            return $d
        }
        let window = (pick "Which window burns?" $windows {|x| $x })
        if $window == null { return $d }
        let hours_answer = (ask-text "Burn when the reset is within how many hours?")
        let hours = (as-num ($hours_answer | default "" | str trim))
        if $hours == null or $hours <= 0 { notice "hours must be a positive number"; return $d }
        let used_answer = (ask-text "…and no more than this percent used?")
        let used = (as-num ($used_answer | default "" | str trim))
        if $used == null or $used <= 0 or $used > 100 { notice "used_max_pct must be above 0 and at most 100"; return $d }
        return (cfg-set $d $base {window: $window, hours: $hours, used_max_pct: $used})
    }
    let what = (pick $"Burn rule of ($id) — the ($rule.window?) window, ($rule.hours?) h, under ($rule.used_max_pct?)% used" [
        "window — which window burns"
        "hours — burn when the reset is within this many hours"
        "used_max_pct — and no more than this percent used"
        "remove the burn rule"
        "(back)"
    ] {|x| $x })
    if $what == null or $what == "(back)" { return $d }
    if $what =~ '^window' {
        let r = (settings-text $d $"($base).window" "Which window burns" "one of: ($windows | str join ', ')" ($rule.window? | default "") {|x| $x } false)
        $r.doc
    } else if $what =~ '^hours' {
        (settings-num $d $"($base).hours" "Burn when the reset is within" "hours, a positive number").doc
    } else if $what =~ '^used' {
        (settings-num $d $"($base).used_max_pct" "No more than this percent used" "0–100, 100 burns the whole window").doc
    } else {
        if (confirm "Remove the burn rule?") { cfg-del $d $base } else { $d }
    }
}

def settings-probe [doc, id: string] {
    mut d = $doc
    let base = $"arbiter.providers.($id).probe"
    let has = (cfg-get $d $base null) != null
    if not $has {
        let what = (pick $"Probe rule of ($id) — none yet" ["add a probe rule — prove recovery with a real request" "(back)"] {|x| $x })
        if $what == null or $what == "(back)" { return $d }
        return (cfg-set $d $base {kind: "chat"})
    }
    let what = (pick $"Probe rule of ($id)" [
        "kind — a 1-token completion (chat) or the 0-token model list (models)"
        "model — which model the probe names; empty = the allowlist default"
        "url — the endpoint; empty = OpenCode's or a known one"
        "enabled — probe this provider at all"
        "remove the probe rule"
        "(back)"
    ] {|x| $x })
    if $what == null or $what == "(back)" { return $d }
    if $what =~ '^kind' {
        (settings-choice $d $"($base).kind" "The request a probe sends" ["chat" "models" "remove"] (cfg-get $d $"($base).kind" "chat")).doc
    } else if $what =~ '^model' {
        (settings-text $d $"($base).model" "Probe model" "a model id; empty clears it" (cfg-get $d $"($base).model" "") {|x| $x } true).doc
    } else if $what =~ '^url' {
        (settings-text $d $"($base).url" "Probe endpoint" "a base url; empty clears it" (cfg-get $d $"($base).url" "") {|x| $x } true).doc
    } else if $what =~ '^enabled' {
        (settings-bool $d $"($base).enabled" "Probe this provider" (cfg-get $d $"($base).enabled" null) true).doc
    } else {
        if (confirm "Remove the probe rule?") { cfg-del $d $base } else { $d }
    }
}

# ----------------------------------------------------------------- schedule --

def settings-schedule [doc] {
    mut d = $doc
    loop {
        let entries = (cfg-get $d "arbiter.schedule" [])
        let names = ($entries | each {|e| $e.name? | default "?" })
        let choice = (pick "Schedule entries" ($names | append "add an entry" | append "(back)") {|x| $x })
        if $choice == null or $choice == "(back)" { return $d }
        if $choice == "add an entry" {
            let r = (settings-entry-add $d)
            $d = $r.doc
        } else {
            $d = (settings-entry-menu $d $choice)
        }
    }
}

def settings-entry-add [doc] {
    let name_answer = (ask-text "Entry name — a short label shown in status, e.g. weekday-day")
    if $name_answer == null or ($name_answer | str trim) == "" { return {doc: $doc, changed: false} }
    let name = ($name_answer | str trim)
    let from = (settings-ask-hhmm $doc "from" "the entry starts at")
    if $from == null { return {doc: $doc, changed: false} }
    let to = (settings-ask-hhmm $doc "to" "the entry ends at; 24:00 runs past midnight")
    if $to == null { return {doc: $doc, changed: false} }
    let ids = (cfg-get $doc "arbiter.providers" {} | columns | sort)
    let order = (pick $"Order — pick the providers in priority order for ($name) ($from)–($to)" $ids {|x| $x } true)
    if ($order | is-empty) { notice "an entry needs at least one provider in its order"; return {doc: $doc, changed: false} }
    let days = (pick "Days — leave all unchecked for every day" ["mon" "tue" "wed" "thu" "fri" "sat" "sun"] {|x| $x } true)
    mut entry = {name: $name, from: $from, to: $to, order: $order}
    if not ($days | is-empty) { $entry = ($entry | insert days $days) }
    {doc: (cfg-set $doc "arbiter.schedule" ((cfg-get $doc "arbiter.schedule" []) | append $entry)), changed: true}
}

def settings-ask-hhmm [doc, which: string, help: string] {
    let answer = (ask-text $"($which) — ($help), HH:MM")
    if $answer == null { return null }
    let val = (as-hhmm ($answer | str trim))
    if $val == null { notice $"not a time: ($answer)" }
    $val
}

def settings-entry-menu [doc, name: string] {
    mut d = $doc
    loop {
        let entries = (cfg-get $d "arbiter.schedule" [])
        let at = (list-with $entries "name" $name)
        if $at == null { return $d }
        let entry = ($entries | get $at)
        let days = (if ($entry.days? | default [] | is-empty) { "every day" } else { $entry.days | str join "," })
        let from = ($entry.from? | default "?")
        let to = ($entry.to? | default "?")
        let shown_order = ($entry.order? | default [] | str join " > ")
        let what = (pick $"Entry ($name) — ($days), ($from)–($to), order ($shown_order)" [
            "from — the entry starts at"
            "to — the entry ends at; 24:00 runs past midnight"
            "days — which days it covers"
            "order — the provider priority inside the entry"
            "thresholds — per-provider, per-window overrides"
            "remove this entry"
            "(back)"
        ] {|x| $x })
        if $what == null or $what == "(back)" { return $d }
        if $what =~ '^from' {
            let val = (settings-ask-hhmm $d "from" "the entry starts at")
            if $val != null { $d = (cfg-set $d $"arbiter.schedule.($at).from" $val) }
        } else if $what =~ '^to' {
            let val = (settings-ask-hhmm $d "to" "the entry ends at; 24:00 runs past midnight")
            if $val != null { $d = (cfg-set $d $"arbiter.schedule.($at).to" $val) }
        } else if $what =~ '^days' {
            let days = (pick "Days — leave all unchecked for every day" ["mon" "tue" "wed" "thu" "fri" "sat" "sun"] {|x| $x } true)
            if ($days | is-empty) {
                $d = (cfg-del $d $"arbiter.schedule.($at).days")
            } else {
                $d = (cfg-set $d $"arbiter.schedule.($at).days" $days)
            }
        } else if $what =~ '^order' {
            let ids = (cfg-get $d "arbiter.providers" {} | columns | sort)
            let order = (pick $"Order for ($name) — in priority order" $ids {|x| $x } true)
            if not ($order | is-empty) { $d = (cfg-set $d $"arbiter.schedule.($at).order" $order) }
        } else if $what =~ '^thresholds' {
            $d = (settings-thresholds $d $at $name)
        } else {
            if (confirm $"Remove entry ($name)?") { return (cfg-set $d "arbiter.schedule" (list-remove $entries "name" $name)) }
        }
    }
}

def settings-thresholds [doc, at: int, name: string] {
    mut d = $doc
    loop {
        let ids = (cfg-get $d "arbiter.providers" {} | columns | sort)
        let choice = (pick $"Thresholds of ($name) — which provider?" ($ids | append "(back)") {|x| $x })
        if $choice == null or $choice == "(back)" { return $d }
        let windows = (cfg-get $d $"arbiter.providers.($choice).windows" {} | columns | sort)
        if ($windows | is-empty) { notice $"($choice) has no windows to threshold"; continue }
        let window = (pick $"Which window of ($choice)?" ($windows | append "add a threshold" | append "(back)") {|x| $x })
        if $window == null or $window == "(back)" { continue }
        let tbase = $"arbiter.schedule.($at).thresholds.($choice).windows.($window)"
        if $window == "add a threshold" {
            let target = (pick "Which provider?" $ids {|x| $x })
            if $target == null { continue }
            let wins = (cfg-get $d $"arbiter.providers.($target).windows" {} | columns | sort)
            if ($wins | is-empty) { notice $"($target) has no windows"; continue }
            let win = (pick "Which window?" $wins {|x| $x })
            if $win == null { continue }
            let answer = (ask-text $"Spent limit for ($target)'s ($win) window inside ($name) — percent used")
            let maxpct = (as-num ($answer | default "" | str trim))
            if $maxpct == null { notice $"not a number: ($answer)"; continue }
            $d = (cfg-set $d $"arbiter.schedule.($at).thresholds.($target).windows.($win)" {max_pct: $maxpct})
        } else {
            let what = (pick $"Threshold — ($choice) · ($window)" [
                "max_pct — count the window spent above this percent"
                "min_remaining — or when less than this is left"
                "remove this threshold"
                "(back)"
            ] {|x| $x })
            if $what == null or $what == "(back)" { continue }
            if $what =~ '^max_pct' {
                let r = (settings-num $d $"($tbase).max_pct" "Spent limit" "percent used, 0–100")
                $d = $r.doc
            } else if $what =~ '^min_remaining' {
                let r = (settings-text $d $"($tbase).min_remaining" "Runs dry at" "an amount such as 0.50 usd; empty clears it" (cfg-get $d $"($tbase).min_remaining" "") {|x| $x } true)
                $d = $r.doc
            } else {
                if (confirm $"Remove the ($window) threshold of ($choice)?") {
                    $d = (cfg-del $d $tbase)
                }
            }
        }
    }
}

# ------------------------------------------------------------------ landing --

# Opened with `a` on the Arbiter page. Runs the whole editor as nested
# dialogs, then hands back the arbiter rows so the page redraws.
export def arbiter-settings [state] {
    # The temp dir is created here so an error inside the editor still gets
    # cleaned up — the catch is the only place that can.
    let tmp = (mktemp -d | str trim)
    let res = (try { arbiter-settings-inner $state $tmp } catch {|err|
        rm -rf $tmp
        let why = ($err.msg | str trim)
        notice $"the settings editor failed: (clip $why 90)"
        arbiter-rows
    })
    $res
}

def arbiter-settings-inner [state, tmp: string] {
    let cfg = (settings-config-path)
    let defaults = (settings-defaults)
    cp $cfg ($tmp | path join "base.toml")
    mut doc = (open --raw $cfg | from toml)
    mut dirty = false
    loop {
        let before = ($doc | to toml)
        ($doc | to toml | save -f ($tmp | path join "draft.toml"))
        let dirt = (if $dirty { "the draft has changes" } else { "no changes yet" })
        let items = [
            {label: "general — the arbiter's own knobs", action: "general"}
            {label: "providers — models, windows, burn, probe per provider", action: "providers"}
            {label: "schedule — entries, order, thresholds", action: "schedule"}
            {label: $"apply the draft — validate first, keep the old file as config.toml.bak  [($dirt)]", action: "apply"}
            {label: "edit the whole file in $EDITOR instead", action: "editfile"}
            {label: "back to the console — discards the draft", action: "quit"}
        ]
        let choice = (pick $"Arbiter settings — ($cfg)" $items {|x| $x.label })
        let action = (try { $choice.action } catch { "quit" })
        if $action == "general" {
            $doc = (settings-general $doc $defaults)
        } else if $action == "providers" {
            $doc = (settings-providers $doc)
        } else if $action == "schedule" {
            $doc = (settings-schedule $doc)
        } else if $action == "apply" {
            if not $dirty {
                notice "nothing changed yet — the draft still matches the config"
            } else {
                let draft = ($tmp | path join "draft.toml")
                let base = ($tmp | path join "base.toml")
                let check = (cli-capture "config" "apply" "--file" $draft "--base" $base "--dry-run")
                if $check.exit_code != 0 {
                    notice $"the draft does not validate: (clip ($check.stderr | str trim) 80)"
                } else if (confirm $"Apply the draft to ($cfg)? — the applied file loses comments; the current file is kept as config.toml.bak") {
                    let res = (cli-capture "config" "apply" "--file" $draft "--base" $base)
                    if $res.exit_code == 0 {
                        notice "applied — the previous file is kept as config.toml.bak"
                        rm -rf $tmp
                        return arbiter-rows
                    }
                    notice $"apply failed: (clip ($res.stderr | str trim) 80)"
                }
            }
        } else if $action == "editfile" {
            # Edit a copy, parse it, adopt it as the new draft AND base — the
            # live file is only ever written by `config apply`.
            let editor = ($env.VISUAL? | default ($env.EDITOR? | default null))
            if $editor == null {
                notice "no $VISUAL or $EDITOR configured"
            } else {
                let hand = ($tmp | path join "hand.toml")
                $doc | to toml | save -f $hand
                run-external $editor $hand
                let read = (try { {ok: true, doc: (open --raw $hand | from toml)} } catch { {ok: false} })
                if $read.ok {
                    $doc = $read.doc
                    cp $hand ($tmp | path join "base.toml")
                } else {
                    notice "the edited copy does not parse — keeping the draft"
                }
            }
        } else {
            rm -rf $tmp
            return arbiter-rows
        }
        if ($doc | to toml) != $before { $dirty = true }
    }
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
    if (($row.provider? | default "") | str starts-with "(") { return arbiter-rows }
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
    if (($row.provider? | default "") | str starts-with "(") { return arbiter-rows }
    cli arbiter fail $row.provider "--probe" "--reason" "held from the console until a probe passes" | ignore
    arbiter-rows
}

# `c` — back in now, whatever put it out.
export def arbiter-clear [state] {
    let row = (highlighted $state "arbiter")
    if (($row.provider? | default "") | str starts-with "(") { return arbiter-rows }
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
    if (($row.provider? | default "") | str starts-with "(") { return arbiter-rows }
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
    if (($row.provider? | default "") | str starts-with "(") { return arbiter-rows }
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
        3 => { schedule-rows }
        _ => { rows }
    }
}

# -------------------------------------------------------------- the tree --

# --------------------------------------------------------------- schedule --
# A read-only, human-readable view of [[arbiter.schedule]]: every entry, when
# it is in force, what it orders, and its per-window limits — with ● marking
# the entry the arbiter is using right now. The schedule lives in the config
# file; the active entry comes from the daemon's status.

def schedule-detail [e] {
    let name = ($e.name? | default "?")
    let days = ($e.days? | default [])
    let days_text = (if ($days | is-empty) { "every day" } else { $days | str join ", " })
    let span = ($e.from? | default "?")
    let to = ($e.to? | default "?")
    let order = ($e.order? | default [])
    let parts = ($order | enumerate | each {|ix|
        let ord = (ordinal ($ix.index + 1))
        $"($ord) choice ($ix.item)"
    })
    let order_text = (if ($parts | is-empty) { "no providers ordered" } else { $parts | str join ", " })
    let th = ($e.thresholds? | default {})
    let th_lines = ($th | items {|provider, spec|
        let wins = ($spec.windows? | default {})
        let wlines = ($wins | items {|wname, w|
            let cap = ($w.max_pct? | default null)
            let floor = ($w.min_remaining? | default null)
            let cap_text = (if $cap == null { "" } else { $" at most ($cap)% used" })
            let floor_text = (if $floor == null { "" } else { $" at least ($floor) left" })
            $"its ($wname) window($cap_text)($floor_text)"
        })
        if ($wlines | is-empty) {
            $"($provider): no window limits"
        } else {
            $"($provider): ($wlines | str join "; ")"
        }
    })
    let th_text = (if ($th_lines | is-empty) { "no per-provider limits" } else { $th_lines | str join "
" })
    [
        $"($name) — ($days_text), ($span)–($to)"
        $"order: ($order_text)"
        $"window limits: ($th_text)"
    ] | str join "
"
}

export def schedule-rows [] {
    let out = (cli-capture "config" "path")
    if $out.exit_code != 0 {
        let why = (clip ($out.stderr | str trim) 120)
        return [{pick: "", name: "(config unreadable)", span: "", days: "", order: "", text: $why}]
    }
    let path = ($out.stdout | str trim)
    let entries = (try { open --raw $path | from toml | get arbiter.schedule } catch { [] })
    if ($entries | is-empty) {
        return [{pick: "", name: "(no schedule entries)", span: "", days: "", order: "", text: "The config has no [[arbiter.schedule]] entries — the arbiter has no time-based policy to show."}]
    }
    let active = (try { (arbiter-status).decision?.schedule? } catch { "" } | default "")
    $entries | each {|e|
        let days = ($e.days? | default [])
        let days_text = (if ($days | is-empty) { "every day" } else { $days | str join ", " })
        let order = ($e.order? | default [])
        let order_text = (if ($order | is-empty) { "—" } else { $order | str join " > " })
        let name = ($e.name? | default "?")
        {
            pick: (if $name == $active { "●" } else { "" })
            name: $name
            span: $"($e.from? | default "?")–($e.to? | default "?")"
            days: $days_text
            order: $order_text
            text: (schedule-detail $e)
        }
    }
}

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
# Three pages; keys 1/2/3 or `[`/`]` switch. Binds are global, so each one
# first checks that its page is on show. The header lines of the Arbiter
# page follow its table's highlighted row (`--from`): every row carries them.
# The page tree. `$in` carries the starting rows: focus is resolved when the
# tree is built, before the refresh hook's first run — a list with no rows
# has nothing to focus and the search box would take the keyboard.
export def build [] {
    $in | tui tab "[1] Queue" [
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
    | tui tab "[2] Quota" [
            (tui split --sizes [38 1fr] [
                (tui table --id providers --columns [provider label kind interval warn stop])
                (tui preview {|row| try { quota-detail $row.provider } catch { "" } })
              ])
        ]
    | tui tab "[3] Arbiter" [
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
    | tui tab "[4] Schedule" [
            (tui split --vertical --sizes [1 1fr] [
                (tui label --data "● marks the entry the arbiter is using right now")
                (tui split --sizes [55 1fr] [
                    (tui table --id schedule --columns [pick name span days order])
                    (tui preview {|row| try { $row.text } catch { "" } })
                  ])
              ])
        ]
    | tui search --bind /
    | tui bind d {|state| if ((seen-page) == 0) { cancel $state } }
    | tui bind f {|state|
        if ((seen-page) == 2) { arbiter-fail $state } else { fire-now $state }
    }
    | tui bind e {|state| if ((seen-page) == 0) { edit-text $state } }
    | tui bind "+" {|state| if ((seen-page) == 0) { nudge $state 15 } }
    | tui bind "=" {|state| if ((seen-page) == 0) { nudge $state 15 } }
    | tui bind "-" {|state| if ((seen-page) == 0) { nudge $state (-15) } }
    | tui bind p {|state| if ((seen-page) == 2) { arbiter-hold $state } }
    | tui bind c {|state| if ((seen-page) == 2) { arbiter-clear $state } }
    | tui bind o {|state| if ((seen-page) == 2) { arbiter-probe $state } }
    | tui bind s {|state| if ((seen-page) == 2) { arbiter-switch $state } }
    | tui bind a {|state| if ((seen-page) == 2) { arbiter-settings $state } }
    | tui bind r {|state| page-rows {page: (seen-page)} }
    | tui bind ctrl+r {|state| page-rows {page: (seen-page)} }
    | tui bind tab {|state| aim-page $state }
    # Enter on a focused table submits the whole console — not what a
    # dashboard should do, so the key does nothing while a page's table has
    # the focus. Scoped with `--when`: a dialog's own Enter must keep working
    # (an outer bind swallows it otherwise), and dialogs focus their select.
    | tui bind enter --when queue {|state| null }
    | tui bind enter --when providers {|state| null }
    | tui bind enter --when arbiter {|state| null }
    | tui label --status "/ filter · a settings (Arbiter) · tab aim · r refresh · q quit"
}

def main [--debug] {
    # The rows go in before the tree is built — focus is resolved at
    # construction time (see build); the hook only refreshes from then on.
    # The exit record (action, focus, values…) is debugging output: hidden
    # unless --debug asks for it, so quitting stays quiet.
    let res = (rows | build | tui run --refresh 1sec {|state| aim-focus $state })
    if $debug { $res } else { null }
}
