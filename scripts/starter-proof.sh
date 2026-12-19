#!/usr/bin/env bash
# Prove that every starter template builds offline from nothing but the crates the workspace
# lockfile pins (SPEC.md §27.3).
#
# The test harness is compiled with the normal Cargo home, so it reuses what the workspace build
# already compiled: a different Cargo home moves every registry source path and rebuilds all of
# them. Only the harness *runs* against the fresh home, which is the one its scaffold builds
# inherit; each scaffold still compiles into its own temporary target directory.
set -euo pipefail

cd "$(dirname "$0")/.."

fresh_home="$(mktemp -d)"
trap 'rm -rf -- "$fresh_home"' EXIT

CARGO_HOME="$fresh_home" cargo fetch --locked
# The offline harness build below needs the normal home populated too; a no-op in CI.
cargo fetch --locked

messages="$fresh_home/build-messages.json"
cargo test --locked --offline -j 2 -p tm-templates --test starter_templates --no-run \
    --message-format=json-render-diagnostics >"$messages"
harness="$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "starter_templates"
    and .profile.test)
    | .executable // empty' "$messages")"

if [[ ! -x "$harness" ]]; then
    echo "starter-proof: could not find the starter_templates test binary in cargo's output" >&2
    exit 1
fi

# Run from the package directory, as `cargo test` would.
cd crates/tm-templates
# --include-ignored adds the negative control, which only holds against the fresh home.
CARGO_HOME="$fresh_home" "$harness" --include-ignored
