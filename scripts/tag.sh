#!/usr/bin/env bash
# Mark the head with the version the files say, annotated, once.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "no X.Y.Z version in Cargo.toml" >&2
    exit 1
}
[ -z "$(git status --porcelain)" ] || {
    echo "tree is dirty" >&2
    exit 1
}
if git rev-parse "refs/tags/v$version" >/dev/null 2>&1; then
    echo "v$version is already tagged" >&2
    exit 1
fi
bash scripts/version-check.sh
note=${*:-}
if [ -n "$note" ]; then
    git tag -a "v$version" -m "v$version: $note"
else
    git tag -a "v$version" -m "v$version"
fi
echo "v$version is marked; git push gh main --follow-tags sends it"
