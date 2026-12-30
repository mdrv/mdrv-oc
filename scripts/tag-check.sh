#!/usr/bin/env bash
# A push that lands on an exact tag must carry an annotated v<version>
# matching what the files say. Untagged heads ask nothing.
set -euo pipefail
cd "$(dirname "$0")/.."
if ! git describe --exact-match --tags >/dev/null 2>&1; then
    exit 0
fi
tag=$(git describe --exact-match --tags)
[ "$(git cat-file -t "$tag")" = "tag" ] || {
    echo "$tag is lightweight - releases go out annotated" >&2
    exit 1
}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[ "$tag" = "v$version" ] || {
    echo "$tag disagrees with the files' v$version" >&2
    exit 1
}
