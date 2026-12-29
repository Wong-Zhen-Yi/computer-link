#!/usr/bin/env bash
# Runs the checks a change needs before a commit, one after another:
#
#   scripts/check.sh [TEST FILTER]
#
# Formatting, clippy on every target, then the tests (all of them, or those
# matching the filter). Uses the dev profile, which compiles this crate several
# times cheaper than --release, and in a linked worktree the target folder all
# worktrees share, so dependencies are built once and Cargo's build lock makes
# concurrent threads take turns instead of each running a compiler that needs
# gigabytes of memory.
#
# Runs every check even when one fails, and exits with 1 if any did.
# Set CARGO_BUILD_JOBS to choose how many compilers run at once.
set -uo pipefail

cd "$(git rev-parse --show-toplevel)" || exit 1
bash scripts/share-worktree-cargo.sh || exit 1

# Leave half the cores to the desktop, games and other threads.
if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
    cores=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo "${NUMBER_OF_PROCESSORS:-2}")
    export CARGO_BUILD_JOBS=$((cores > 1 ? cores / 2 : 1))
fi

failed=()
check() {
    echo "==> $*"
    "$@" || failed+=("$*")
}

check cargo fmt --check
# Clippy only typechecks and lints (no LLVM codegen); disabling incremental
# avoids ~400 MB of separate clippy incremental caches per worktree.
check env CARGO_INCREMENTAL=0 cargo clippy --locked --all-targets
check cargo test --locked --no-fail-fast "$@"

# Reclaim stale worktree, updater, and dependency build caches without
# disturbing active or recently written artifacts.
bash scripts/prune-target.sh --quiet || true

if ((${#failed[@]})); then
    printf 'FAILED: %s\n' "${failed[@]}" >&2
    exit 1
fi
echo "All checks passed."
