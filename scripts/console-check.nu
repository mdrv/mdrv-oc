# CI check for the Nushell console — pure nu so it runs on every CI OS.
# scripts/console-check.sh is the bash door and skips where nu is missing;
# a parse error shows up as the spawned nu failing.
#
# What it pins, headlessly:
#   1. the widget tree builds and shows all three pages,
#   2. the three reads answer against a fake mdrv-oc (placeholders included),
#   3. an unreachable mdrv-oc degrades to the "(arbiter status failed)" row.
# The dialogs (confirm/probe/switch) need a real terminal — they are driven
# under a pty by hand, not here: `tui debug` cannot run nested `tui run`.

cd ($env.FILE_PWD | path dirname) # repo root

# 1. The page tree builds: every widget id is in the tree, and each page
# renders its own table's headers (a `tui debug` shows only the active page).
let ids = (nu --no-config-file -c 'use nu/console.nu; console build | debug')
for want in ["queue" "providers" "arbiter" "quota" "search-0"] {
    if not ($ids | str contains $want) {
        error make {msg: $"the console widget tree lost ($want)"}
    }
}
let screen0 = (nu --no-config-file -c
    'use nu/console.nu; [[due id prompt]; ["-" "-" "-"]] | console build | tui debug --size [120 30] | get screen')
if not ($screen0 | str contains "due") {
    error make {msg: "the console Queue page lost its table headers"}
}
let screen3 = (nu --no-config-file -c
    'use nu/console.nu; [[due id prompt]; ["-" "-" "-"]] | console build | tui debug --size [120 30] --keys [3] | get screen')
for want in ["provider" "health" "standing"] {
    if not ($screen3 | str contains $want) {
        error make {msg: $"the console Arbiter page lost ($want)"}
    }
}
let screen2 = (nu --no-config-file -c
    'use nu/console.nu; [[due id prompt]; ["-" "-" "-"]] | console build | tui debug --size [120 30] --keys [2] | get screen')
# The 38-wide split elides narrow headers ("provi", "inter"), so pin the
# columns that render in full.
for want in ["warn" "stop"] {
    if not ($screen2 | str contains $want) {
        error make {msg: $"the console Quota page lost ($want)"}
    }
}

# A fake mdrv-oc behind a sh shim — the console launches $MDRV_OC_BIN as a
# plain executable, so the nu script alone cannot be the target.
let tmp = (mktemp -d)
let shim = ($tmp | path join "mdrv-oc")
let fake = ($env.PWD | path join "scripts" "fake-mdrv-oc.nu")
$"#!/bin/sh\nexec nu --no-config-file ($fake) -- \"$@\"\n" | save -f $shim
chmod +x $shim

def expect [got: any, want: string, what: string] {
    if $got != $want {
        error make {msg: $"the console ($what) read ($got | to json --raw), wanted ($want)"}
    }
}

$env.MDRV_OC_BIN = $shim

# 2. The three reads answer — with nothing behind the fake, each page shows
# its placeholder so the table never goes empty (an empty list cannot take
# focus and the search box would steal the keyboard).
expect (nu --no-config-file -c 'use nu/console.nu; console rows | get 0.prompt') "nothing scheduled" "queue"
expect (nu --no-config-file -c 'use nu/console.nu; console quota-rows | get 0.label') "nothing configured" "quota"
expect (nu --no-config-file -c 'use nu/console.nu; console arbiter-rows | get 0.standing') "off" "arbiter"

# 3. An unreachable mdrv-oc degrades instead of erroring the page.
$env.FAKE_MODE = "fail"
expect (nu --no-config-file -c 'use nu/console.nu; console arbiter-rows | get 0.provider') "(arbiter status failed)" "broken arbiter"
expect (nu --no-config-file -c 'use nu/console.nu; console arbiter-rows | get 0.standing') "error" "broken arbiter"

rm -rf $tmp
print 'console: ok'
