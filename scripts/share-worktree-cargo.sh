#!/usr/bin/env bash
# Run from a linked worktree, for example as a T3 Code worktree setup script.
set -euo pipefail

worktree=$(git rev-parse --show-toplevel)
common_git_dir=$(git rev-parse --path-format=absolute --git-common-dir)
checkout=${common_git_dir%/*}

if [[ ! -f "$worktree/.git" || "$checkout" -ef "$worktree" ]]; then
    exit 0
fi

config="$worktree/.cargo/config.toml"
if [[ -e "$config" || -L "$config" || -e "$worktree/.cargo/config" || -L "$worktree/.cargo/config" ]]; then
    exit 0
fi

target="$checkout/target/t3-worktrees"
# Git emits forward-slash paths on Windows. Escape TOML basic-string syntax.
target=${target//\\/\\\\}
target=${target//\"/\\\"}
mkdir -p "$worktree/.cargo"
(
    set -o noclobber
    printf '[build]\ntarget-dir = "%s"\n' "$target" > "$config"
)
