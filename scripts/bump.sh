#!/usr/bin/env bash
# Say the version, refresh the lock, verify, and commit. Refuses a
# dirty tree, a version that is not X.Y.Z, one that does not come
# after the current one, and one that is tagged already.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -eq 1 ] || {
    echo "usage: bump X.Y.Z" >&2
    exit 2
}
version=$1
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "not X.Y.Z: $version" >&2
    exit 2
}
[ -z "$(git status --porcelain)" ] || {
    echo "tree is dirty - commit first" >&2
    exit 1
}
current=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[ "$current" != "$version" ] || {
    echo "already at $version" >&2
    exit 1
}
[ "$(printf '%s\n%s\n' "$current" "$version" | sort -V | head -1)" = "$current" ] || {
    echo "$version does not come after $current" >&2
    exit 1
}
if git rev-parse "refs/tags/v$version" >/dev/null 2>&1; then
    echo "v$version is already tagged" >&2
    exit 1
fi
sed -i "0,/^version = \".*\"\$/s//version = \"$version\"/" Cargo.toml
cargo update -w --quiet
bash scripts/version-check.sh
git add Cargo.toml Cargo.lock
git commit -m "chore: release v$version"
