#!/bin/bash
# Runs the workspace and plugin gates in a Linux container, from any host
# with Docker: a local answer to what CI's Ubuntu job will say, and a way to
# run the gates on a Windows machine whose policy blocks freshly built
# executables. The target directory and the registry live in named volumes,
# so the host's target/ is never touched and a second run is incremental.
#
# The repository builds on its own, so the container mounts the checkout
# alone, read only at /ws/Omnix.
#   docker build -t omnix-gates -f scripts/gates.Dockerfile scripts
#   [GATES_NAME=<name>] scripts/gates-linux.sh [Omnix checkout]
set -u
# `pwd -W` gives Git Bash on Windows a C:/ path Docker can mount; any other
# shell falls back to plain `pwd`.
HERE="$(cd "$(dirname "$0")/.." && (pwd -W 2>/dev/null || pwd))"
# An explicit checkout is normalised too: a Git Bash /c/... path mounts
# nothing the container can read.
SRC="$(cd "${1:-$HERE}" && (pwd -W 2>/dev/null || pwd))"
# GATES_NAME gives a run its own target volume, for two checkouts (two git
# worktrees, say) gated at the same time: two containers on one volume wait
# on each other's cache lock. Unset, every run shares one volume.
TARGET_VOL="omnix-target${GATES_NAME:+-$GATES_NAME}"
# GATES_SUBDIR keeps two checkouts that share one volume apart: both mount
# at /ws/Omnix, so cargo would take one tree's artifacts for the other's
# (a lib built from one branch, a test binary from another). Each checkout
# names its own folder inside the volume; unset, the volume's root.
TARGET_DIR="/target${GATES_SUBDIR:+/$GATES_SUBDIR}"
# --init reaps what a test's killed children leave behind, so a kill check
# (a_deadline_kills_what_the_cli_started) never sees a zombie as alive.
MSYS_NO_PATHCONV=1 docker run --rm --init \
  -v "$SRC:/ws/Omnix:ro" -v "$TARGET_VOL:/target" -v omnix-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR="$TARGET_DIR" -e CARGO_TERM_COLOR=never -w /ws/Omnix omnix-gates bash -c '
    fail=0
    cargo fmt --all --check                                        || fail=1
    cargo fmt --manifest-path apps/omnix-desktop/Cargo.toml --check || fail=1
    cargo clippy --workspace --all-targets --locked -- -D warnings || fail=1
    cargo test --workspace --locked --no-fail-fast                 || fail=1
    cargo clippy -p omnix-app --all-targets --features hello --locked -- -D warnings || fail=1
    cargo test -p omnix-app --features hello --locked --test plugins || fail=1
    cargo test -p omnix-app --features hello --locked --test mods    || fail=1
    exit $fail'
