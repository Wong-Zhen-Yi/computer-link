#!/usr/bin/env bash
# Measures what building Computer Link costs, the way updates build it.
#
#   scripts/bench-build.sh [FROM] [TO]
#
# FROM and TO are commits (default HEAD~1 and HEAD). In a private checkout and
# target directory under target/bench, it builds FROM with the `release-update`
# profile, then moves the same checkout to TO and builds again, which is what
# an update from FROM to TO pays. It then times a rebuild after touching
# src/lib.rs, the release test build and the test run, and records the size
# of the program. Prints one JSON object.
#
# Runs on Linux and macOS, and on Windows in Git Bash. Delete target/bench to
# start from a clean build; the first build then includes every dependency.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
from=$(git -C "$repo" rev-parse --short "${1:-HEAD~1}")
to=$(git -C "$repo" rev-parse --short "${2:-HEAD}")
bench="$repo/target/bench"
src="$bench/src"
export CARGO_TARGET_DIR="$bench/build"
exe="$CARGO_TARGET_DIR/release-update/computer-link"
[[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* ]] && exe="$exe.exe"

now_ms() { date +%s%3N; }

# Seconds `cargo build` takes, or "null" when it fails (its log stays in target/bench).
build() {
    local log="$bench/$1.log" start
    start=$(now_ms)
    if cargo build --locked --profile release-update --bin computer-link >"$log" 2>&1; then
        awk -v ms=$(($(now_ms) - start)) 'BEGIN { printf "%.1f", ms / 1000 }'
    else
        echo null
    fi
}

mkdir -p "$bench"
if [[ ! -e "$src/.git" ]]; then
    git -C "$repo" worktree add --detach "$src" "$from" >/dev/null 2>&1
fi
cd "$src"

git checkout -q --detach "$from"
first_s=$(build first)
git checkout -q --detach "$to"
update_s=$(build update)
touch src/lib.rs
touch_s=$(build touch)

size=$(wc -c <"$exe" | tr -d ' ')
stripped=null
if command -v strip >/dev/null && [[ "$exe" != *.exe ]]; then
    cp "$exe" "$bench/stripped" && strip "$bench/stripped" && stripped=$(wc -c <"$bench/stripped" | tr -d ' ')
fi

start=$(now_ms)
tests=$(cargo test --locked --release --lib --no-run --message-format=json 2>"$bench/test-build.log" |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)
test_build_s=$(awk -v ms=$(($(now_ms) - start)) 'BEGIN { printf "%.1f", ms / 1000 }')
start=$(now_ms)
"$tests" >"$bench/test-run.log" 2>&1 || true
test_run_s=$(awk -v ms=$(($(now_ms) - start)) 'BEGIN { printf "%.1f", ms / 1000 }')
result=$(grep 'test result' "$bench/test-run.log" | tail -1 | sed 's/^test result: //; s/"//g')

cat <<EOF
{"os":"$(uname -s)","cores":$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo "${NUMBER_OF_PROCESSORS:-null}"),"rustc":"$(rustc -V | cut -d' ' -f2)","from":"$from","to":"$to","files_changed":$(git -C "$repo" diff --name-only "$from" "$to" | wc -l | tr -d ' '),"first_build_s":$first_s,"update_build_s":$update_s,"touch_rebuild_s":$touch_s,"program_bytes":$size,"stripped_bytes":$stripped,"test_build_s":$test_build_s,"test_run_s":$test_run_s,"tests":"$result"}
EOF
