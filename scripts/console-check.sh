#!/usr/bin/env bash
# The embedded nushell console, checked headlessly. The check itself is
# scripts/console-check.nu (pure nu, so Windows can run it too); this
# wrapper skips where nu is not installed (CI's Windows and macOS jobs).
set -euo pipefail
cd "$(dirname "$0")/.."
if ! command -v nu >/dev/null 2>&1; then
    echo "console-check: nu not found, skipping"
    exit 0
fi
exec nu --no-config-file scripts/console-check.nu
