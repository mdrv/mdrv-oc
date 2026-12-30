#!/usr/bin/env bash
# Every place the repo keeps a version must say the same thing: the
# manifest and the lock.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[ -n "$version" ] || {
    echo "no version in Cargo.toml" >&2
    exit 1
}
found=$(grep -A1 '^name = "mdrv-oc"$' Cargo.lock) || {
    echo "Cargo.lock has no mdrv-oc" >&2
    exit 1
}
grep -q "version = \"$version\"" <<<"$found" || {
    echo "Cargo.lock has mdrv-oc not at $version" >&2
    exit 1
}
echo "version: v$version"
