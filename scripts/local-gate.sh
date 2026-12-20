#!/usr/bin/env bash
#
# Local validation gate: everything .github/workflows/ci.yml runs, plus the
# repository checks CI does not cover, so a change can be validated without
# spending CI minutes.
#
# What this cannot reproduce: CI executes the test suite on Linux, Windows,
# and macOS runners. This script executes tests on the host only. It
# substitutes a cross-compiled `cargo check` for the Windows leg, which
# type-checks the cfg(windows) code (the self-update backup-and-swap path,
# the identity key ACL hardening) without running it. There is no macOS
# substitute: ring and aws-lc-sys need the Apple SDK to build, so an Apple
# target cannot even be checked here. The only macOS-specific code is
# current_asset_name(), whose string literals the asset-name step below
# verifies against the release workflow.
#
# Steps are run to completion rather than stopping at the first failure, so
# one run reports everything that is broken. Exit status is 0 only when no
# step failed.
#
# A missing tool is treated according to what the step protects. The advisory
# audit and the MSRV check are required: when hosted CI is unavailable this
# script is the only gate, and a security or compatibility check that passes
# by being absent is a hole in it, so a missing cargo-audit or MSRV toolchain
# fails the run with the command that installs it. Pass --allow-skips on a
# machine that cannot have them, to report those steps as skipped instead.
# The remaining tool-dependent steps (the Windows cross-check and the
# dashboard tests) duplicate coverage or depend on the host, and are always
# skipped with a message when their tool is absent.
#
# Usage: scripts/local-gate.sh [--allow-skips]

set -uo pipefail

ALLOW_SKIPS=0
for arg in "$@"; do
    case "$arg" in
        --allow-skips) ALLOW_SKIPS=1 ;;
        -h|--help)
            echo "usage: scripts/local-gate.sh [--allow-skips]"
            echo "  --allow-skips  report a missing cargo-audit or MSRV toolchain as skipped"
            echo "                 instead of failing the run"
            exit 0
            ;;
        *)
            echo "unknown argument: $arg (try --help)" >&2
            exit 2
            ;;
    esac
done

cd "$(git rev-parse --show-toplevel)" || exit 1

# On a Windows host the test step already executes the cfg(windows) code, so
# there is nothing to cross-check. It also must not get the cross toolchain
# variables below: they are keyed by target triple, and on a windows-gnu host
# that triple is the host itself, so they would redirect every native C build
# (ring, aws-lc-sys) to tools that only exist under those names on Linux.
HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
case "$HOST_TRIPLE" in
    *-windows-*) HOST_IS_WINDOWS=1 ;;
    *) HOST_IS_WINDOWS=0 ;;
esac

# Cross-compiling ring and aws-lc-sys to Windows needs a C toolchain for the
# target. mingw provides it; without these the windows-gnu step is skipped.
if [ "$HOST_IS_WINDOWS" -eq 0 ]; then
    export CC_x86_64_pc_windows_gnu="${CC_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-gcc}"
    export CXX_x86_64_pc_windows_gnu="${CXX_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-g++}"
    export AR_x86_64_pc_windows_gnu="${AR_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-ar}"
fi

PASSED=()
FAILED=()
SKIPPED=()

log() { printf '\n\033[1m== %s ==\033[0m\n' "$1"; }

# run <name> <command...>
run() {
    local name="$1"
    shift
    log "$name"
    if "$@"; then
        PASSED+=("$name")
    else
        FAILED+=("$name")
    fi
}

skip() {
    local name="$1" why="$2"
    log "$name"
    printf 'SKIPPED: %s\n' "$why"
    SKIPPED+=("$name ($why)")
}

# require <name> <how to install>
#
# For a step whose tool is missing and whose absence must not pass silently.
# Fails the run unless --allow-skips was given.
require() {
    local name="$1" how="$2"
    if [ "$ALLOW_SKIPS" -eq 1 ]; then
        skip "$name" "$how (skipped by --allow-skips)"
        return
    fi
    log "$name"
    printf 'MISSING: %s\n' "$how"
    printf 'This step is required. Install the tool, or pass --allow-skips.\n'
    FAILED+=("$name (required tool missing: $how)")
}

# --- ci.yml: lint job -------------------------------------------------------

run "fmt" cargo fmt --all -- --check
run "clippy" cargo clippy --all-targets --all-features -- -D warnings

# --- ci.yml: msrv job -------------------------------------------------------
# Keep the toolchain in step with rust-version in Cargo.toml.

MSRV="$(grep -m1 '^rust-version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
if rustup toolchain list | grep -q "^${MSRV}-"; then
    run "msrv (${MSRV})" cargo "+${MSRV}" check --workspace
else
    require "msrv (${MSRV})" "toolchain not installed; rustup toolchain install ${MSRV}"
fi

# --- ci.yml: test job (host platform only) ----------------------------------

run "test" cargo test --all
run "release build" cargo build --release

# --- stands in for ci.yml's windows matrix leg ------------------------------

if [ "$HOST_IS_WINDOWS" -eq 1 ]; then
    skip "windows cross-check" \
        "host is Windows ($HOST_TRIPLE); the test step runs the cfg(windows) code natively"
elif rustup target list --installed | grep -q '^x86_64-pc-windows-gnu$' \
    && command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
    run "windows cross-check (type-check only)" \
        cargo check --workspace --all-targets --target x86_64-pc-windows-gnu
else
    skip "windows cross-check" \
        "needs: rustup target add x86_64-pc-windows-gnu, and mingw-w64 for the C deps"
fi

# --- ci.yml: audit job ------------------------------------------------------

if command -v cargo-audit >/dev/null 2>&1; then
    run "cargo audit" cargo audit
else
    require "cargo audit" "not installed; cargo install --locked cargo-audit"
fi

# --- repository checks CI does not run --------------------------------------

if command -v node >/dev/null 2>&1; then
    run "dashboard markdown tests" node scripts/test-dashboard-md.js
    run "dashboard served-by tests" node scripts/test-dashboard-served.js
else
    skip "dashboard markdown tests" "node not installed"
    skip "dashboard served-by tests" "node not installed"
fi

# The self-updater picks its download by hardcoded asset name, and the release
# workflow uploads by hardcoded asset name. Nothing links the two, so a rename
# or a new target can silently break self-update on a platform that builds
# fine. This is also the only coverage the macOS-only branches of
# current_asset_name() get, since no Apple target can be built here.
check_asset_names() {
    local from_updater from_workflow
    from_updater="$(grep -oE '"infermesh-(linux|macos|windows)-[a-z0-9_]+(\.exe)?"' \
        crates/infermesh-cli/src/self_update.rs | tr -d '"' | sort -u)"
    from_workflow="$(grep -oE 'raw_asset: infermesh-[a-z0-9_.-]+' \
        .github/workflows/release.yml | sed 's/raw_asset: //' | sort -u)"
    if [ -z "$from_updater" ] || [ -z "$from_workflow" ]; then
        echo "could not extract asset names from one side; the patterns need updating"
        return 1
    fi
    if [ "$from_updater" != "$from_workflow" ]; then
        echo "self-update and the release workflow disagree on asset names:"
        diff <(echo "$from_updater") <(echo "$from_workflow")
        return 1
    fi
    while IFS= read -r line; do printf '  %s\n' "$line"; done <<<"$from_updater"
    echo "updater and release workflow agree"
}
run "release asset names" check_asset_names

# Repository style rule: no U+2014 in committed content.
#
# The pattern is built from its code point rather than written literally. A
# literal would put the character in this file, which git grep searches like
# any other tracked file, so the check would report itself and never pass.
check_no_em_dash() {
    local em_dash hits
    em_dash="$(printf '\xe2\x80\x94')"
    hits="$(git grep -n -- "$em_dash" -- . || true)"
    if [ -n "$hits" ]; then
        echo "em dash (U+2014) found in tracked content:"
        echo "$hits"
        return 1
    fi
    echo "no em dashes in tracked content"
}
run "em dash scan" check_no_em_dash

# --- summary ----------------------------------------------------------------

log "summary"
for s in "${PASSED[@]:-}"; do [ -n "$s" ] && printf '  \033[32mPASS\033[0m  %s\n' "$s"; done
for s in "${SKIPPED[@]:-}"; do [ -n "$s" ] && printf '  \033[33mSKIP\033[0m  %s\n' "$s"; done
for s in "${FAILED[@]:-}"; do [ -n "$s" ] && printf '  \033[31mFAIL\033[0m  %s\n' "$s"; done

if [ "${#FAILED[@]}" -gt 0 ]; then
    printf '\ngate failed: %d step(s)\n' "${#FAILED[@]}"
    exit 1
fi

if [ "${#SKIPPED[@]}" -gt 0 ]; then
    printf '\ngate passed, but %d step(s) could not run in this environment\n' \
        "${#SKIPPED[@]}"
    exit 0
fi

printf '\ngate passed\n'
