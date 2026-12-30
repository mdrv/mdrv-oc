#!/usr/bin/env bash
# The embedded nushell console: parse the script and build its widget
# tree headlessly. Skips itself where nu is not installed (CI's
# Windows and macOS jobs).
set -euo pipefail
cd "$(dirname "$0")/.."
if ! command -v nu >/dev/null 2>&1; then
    echo "console-check: nu not found, skipping"
    exit 0
fi
out=$(nu --no-config-file -c 'use nu/console.nu; console build | debug') || {
    echo "the console script does not parse or build" >&2
    exit 1
}
grep -q 'quota' <<<"$out" || {
    echo "the console widget tree lost its quota pane" >&2
    exit 1
}
echo "console: ok"
