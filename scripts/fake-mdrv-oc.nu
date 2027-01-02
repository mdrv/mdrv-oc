# A fake `mdrv-oc` for the console check: it answers the four reads the
# console makes (queue, quota, arbiter status, config path) without touching
# a daemon.
# FAKE_MODE = "fail" makes `arbiter status` exit 1 so the check can pin the
# console's failure row. Run it through the sh shim console-check.nu writes
# to a temp dir — the console launches $MDRV_OC_BIN as a plain executable.

def main [...rest] {
    let argv = ($rest | str join " ")
    if ($env.FAKE_MODE? | default "ok") == "fail" and ($argv | str contains "arbiter status") {
        print -e "arbiter: the daemon is unreachable (fake)"
        exit 1
    }
    if ($argv | str contains "session prompt list") {
        print '{"pending": [], "recent": []}'
    } else if ($argv | str contains "config path") {
        # FAKE_CONFIG names a small config fixture the check writes, so the
        # schedule page has an [[arbiter.schedule]] entry to render.
        print ($env.FAKE_CONFIG? | default "")
    } else if ($argv | str contains "quota list") {
        print '[]'
    } else if ($argv | str contains "quota status") {
        print 'GLM 5.0% · resets in 2h'
    } else if ($argv | str contains "arbiter status") {
        # The smallest status the console accepts: arbiter enabled=false and
        # no candidates renders the "(no providers)" placeholder row.
        {
            enabled: false
            decision: {
                pick: null
                candidates: []
                schedule: ($env.FAKE_ACTIVE? | default "")
                window: ""
                timezone: "UTC"
                local_time: "-"
                at_ms: 0
                order: []
            }
            held: {}
            down: {}
            probe: {}
            burn: {}
            sessions: []
            log: []
            probe_interval_secs: 0
            defaults: { agents: [], restore: [], error: null, patched: null }
        } | to json --raw | print
    } else {
        print '{}'
    }
}
