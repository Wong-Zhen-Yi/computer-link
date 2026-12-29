#!/usr/bin/env bash
# Run from a linked worktree, for example as a T3 Code worktree setup script.
#
# Points the worktree at a target folder all linked worktrees share, so
# dependencies compile once, and gives this crate its own cache there.
#
# Cargo names a workspace's build files after its path inside the workspace,
# which is the same in every worktree, and decides what to rebuild by file time.
# Without the second part, a worktree whose files are older than the last build
# silently runs the program and tests of whichever worktree built last. The
# number of codegen units is part of those names, so a different number for each
# worktree keeps them apart. It is close to Cargo's default of 256 for debug
# builds and 16 for release builds.
set -euo pipefail

worktree=$(git rev-parse --show-toplevel)
common_git_dir=$(git rev-parse --path-format=absolute --git-common-dir)
checkout=${common_git_dir%/*}

if [[ ! -f "$worktree/.git" || "$checkout" -ef "$worktree" ]]; then
    exit 0
fi

# Reclaim stale artifacts from older deleted/idle worktrees in the shared cache.
if [[ -f "$worktree/scripts/prune-target.sh" ]]; then
    bash "$worktree/scripts/prune-target.sh" --target-dir "$checkout/target/t3-worktrees" --quiet || true
fi

target="$checkout/target/t3-worktrees"
# Git emits forward-slash paths on Windows. Escape TOML basic-string syntax.
target=${target//\\/\\\\}
target=${target//\"/\\\"}
shared=$(printf '[build]\ntarget-dir = "%s"' "$target")

config="$worktree/.cargo/config.toml"
if [[ -L "$config" || -e "$worktree/.cargo/config" || -L "$worktree/.cargo/config" ]]; then
    exit 0
fi
# Leave a config someone wrote alone, but replace what this script wrote before
# it gave each worktree its own cache.
if [[ -e "$config" && "$(tr -d '\r' <"$config")" != "$shared" ]]; then
    exit 0
fi

# Creating a folder is atomic, so two worktrees never get the same number. They
# are kept outside the target folder and never reused: files of a deleted
# worktree, or a config from before the target folder was cleaned, must not
# match a new worktree.
ids="$common_git_dir/computer-link-worktree-ids"
mkdir -p "$ids"
id=1
until mkdir "$ids/$id" 2>/dev/null; do
    if [[ ! -d "$ids/$id" ]]; then
        echo "cannot create $ids/$id" >&2
        exit 1
    fi
    id=$((id + 1))
done

mkdir -p "$worktree/.cargo"
written="$config.$$"
cat >"$written" <<EOF
$shared

# Keeps this worktree's build apart from the others'. See
# scripts/share-worktree-cargo.sh before changing it.
[profile.dev.package.computer-link]
codegen-units = $((256 + id))

[profile.release.package.computer-link]
codegen-units = $((16 + id))
EOF
mv "$written" "$config"
