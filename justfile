# mdrv-oc's every command. prek.toml only calls these recipes, so a commit and a push run the same gate a person does.
set shell := ["bash", "-cu"]

# list every recipe
default:
    @just --list

# format the rust code, by hand: a hook never rewrites a file
fmt:
    cargo fmt

# everything a commit must pass first: the format, the shell scripts, the versions
check:
    cargo fmt -- --check
    shellcheck scripts/*.sh
    bash scripts/version-check.sh

# the whole suite: clippy, then every test, and the embedded console's parse check
test:
    scripts/test.sh

# compile with the oldest rust the crate promises (rust-version in Cargo.toml), as ci does
msrv:
    cargo +$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml) check --all-targets

# everything a push and a release must pass first: check, then test
gate: check
    just test

# say the version and commit it
bump version:
    bash scripts/bump.sh "{{version}}"

# mark the head with the version the files say, annotated, once
tag *note:
    bash scripts/tag.sh "{{note}}"
