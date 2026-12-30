#!/usr/bin/env bash
# Prunes stale Cargo build artifacts (old worktree codegen-unit caches,
# historical dependency unit hashes, and old incremental sessions) without
# disturbing active builds or forcing dependency rebuilds.
#
# Usage:
#   scripts/prune-target.sh [--target-dir DIR ...] [--min-age SECS | --now] [--quiet]
#
# Runs on Linux, macOS, and Windows (Git Bash).
set -euo pipefail

min_age=600
quiet=0
targets=()

while (($# > 0)); do
    case "$1" in
        --target-dir)
            [[ $# -ge 2 ]] || { echo "missing value for --target-dir" >&2; exit 2; }
            targets+=("$2")
            shift 2
            ;;
        --min-age)
            [[ $# -ge 2 ]] || { echo "missing value for --min-age" >&2; exit 2; }
            min_age="$2"
            shift 2
            ;;
        --now)
            min_age=0
            shift
            ;;
        --quiet|-q)
            quiet=1
            shift
            ;;
        -h|--help)
            sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if ((${#targets[@]} == 0)); then
    common_git_dir=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
    if [[ -n "$common_git_dir" ]]; then
        checkout=${common_git_dir%/*}
    else
        checkout=$(pwd)
    fi
    targets=(
        "$checkout/target/t3-worktrees"
        "$checkout/target"
    )
fi

# Detect stat flag once (GNU stat on Linux/Git Bash vs BSD stat on macOS).
if stat -c %Y . >/dev/null 2>&1; then
    stat_mtime() { stat -c %Y "$1" 2>/dev/null || echo 0; }
else
    stat_mtime() { stat -f %m "$1" 2>/dev/null || echo 0; }
fi

has_flock=0
if command -v flock >/dev/null 2>&1; then
    has_flock=1
fi

now=$(date +%s)
cutoff=$((now - min_age))
removed=0

profile_locked() {
    local profile_dir="$1" lock
    ((has_flock)) || return 1
    for lock in ".cargo-lock" ".cargo-build-lock" ".cargo-artifact-lock"; do
        if [[ -f "$profile_dir/$lock" ]]; then
            if ! flock -n -s "$profile_dir/$lock" true 2>/dev/null; then
                return 0
            fi
        fi
    done
    return 1
}

# Newest mtime of a directory or its immediate children (plus fingerprint
# invoked.timestamp when present).
recent_mtime() {
    local dir="$1" best t child
    best=$(stat_mtime "$dir")
    if [[ -e "$dir/fingerprint/invoked.timestamp" ]]; then
        t=$(stat_mtime "$dir/fingerprint/invoked.timestamp")
        ((t > best)) && best=$t
    fi
    for child in "$dir"/*; do
        [[ -e "$child" ]] || continue
        t=$(stat_mtime "$child")
        ((t > best)) && best=$t
    done
    printf '%s\n' "$best"
}

is_hex16() {
    [[ "$1" =~ ^[0-9a-fA-F]{16}$ ]]
}

# Prunes `build/<pkg>/<16hex>` directories (Cargo build-dir layout).
# Keeps the newest unit per `(fingerprint_kind, has_codegen)` so both clippy
# (`.rmeta`-only) and build/test (`.rlib`/bin) stay warm while older worktree
# and dependency hashes are removed.
prune_build_units() {
    local profile_dir="$1" profile_name="$2"
    local build_dir="$profile_dir/build"
    [[ -d "$build_dir" ]] || return 0

    local fast_cap=2
    if [[ "$profile_name" == release* ]]; then
        fast_cap=1
    fi

    local pkg pkg_name
    for pkg in "$build_dir"/*; do
        [[ -d "$pkg" ]] || continue
        pkg_name=${pkg##*/}
        # Legacy `<pkg>-<16hex>` directories are handled separately below.
        if [[ "$pkg_name" =~ -[0-9a-fA-F]{16}$ ]]; then
            continue
        fi

        local hashes=() h hname
        for h in "$pkg"/*; do
            [[ -d "$h" ]] || continue
            hname=${h##*/}
            if is_hex16 "$hname"; then
                hashes+=("$h")
            fi
        done
        # Fast path: skip dependencies that have no duplicate hashes.
        if ((${#hashes[@]} <= fast_cap)) && [[ "$pkg_name" != "computer-link" ]]; then
            continue
        fi
        ((${#hashes[@]} > 1)) || continue

        local records="" fp fp_key unit_sig has_codegen out_f mt
        for h in "${hashes[@]}"; do
            fp_key="unknown"
            unit_sig=""
            for fp in "$h"/fingerprint/*.json; do
                if [[ -f "$fp" ]]; then
                    fp_key=${fp##*/}
                    # Dependencies can legitimately have multiple live units at once
                    # (e.g. syn v1 + syn v2, host proc-macro vs target builds, or
                    # different feature sets). Key by version/features/profile so we
                    # only prune superseded builds of the same unit.
                    if [[ "$pkg_name" != "computer-link" ]]; then
                        unit_sig=$(grep -oE '"(features|target|profile|path|compile_kind)":(\[[^]]*\]|"[^"]*"|[0-9]+)' "$fp" 2>/dev/null | tr '\n' ';' || true)
                    fi
                    break
                fi
            done
            has_codegen=0
            if [[ -d "$h/out" ]]; then
                for out_f in "$h"/out/*; do
                    [[ -e "$out_f" ]] || continue
                    case "${out_f##*/}" in
                        *.rmeta|*.d|*.txt) ;;
                        *) has_codegen=1; break ;;
                    esac
                done
            fi
            mt=$(recent_mtime "$h")
            records+="${fp_key}:${has_codegen}:${unit_sig}	${mt}	${h}"$'\n'
        done

        local stale
        while IFS= read -r stale; do
            [[ -n "$stale" ]] || continue
            rm -rf "$stale" 2>/dev/null && removed=$((removed + 1)) || true
        done < <(
            printf '%s' "$records" \
                | sort -t $'\t' -k1,1 -k2,2nr \
                | awk -F $'\t' -v cutoff="$cutoff" '
                    $1 != prev { prev = $1; next }
                    $2 + 0 <= cutoff { print $3 }
                '
        )
    done
}

# Prunes legacy `build/<pkg>-<16hex>`, `deps/`, and `.fingerprint/` entries.
prune_legacy_units() {
    local profile_dir="$1" profile_name="$2"
    local keep=2
    if [[ "$profile_name" == release* ]]; then
        keep=1
    fi

    local dir_name entry base stem prefix ext mt records stale
    for dir_name in "build" "deps" ".fingerprint"; do
        [[ -d "$profile_dir/$dir_name" ]] || continue
        records=""
        for entry in "$profile_dir/$dir_name"/*; do
            [[ -e "$entry" ]] || continue
            base=${entry##*/}
            stem=${base%%.*}
            [[ "$stem" =~ ^(.+)-([0-9a-fA-F]{16})$ ]] || continue
            prefix=${BASH_REMATCH[1]}
            if [[ "$base" == *.* ]]; then
                ext=${base#*.}
            else
                ext=""
            fi
            mt=$(stat_mtime "$entry")
            records+="${prefix}:${ext}	${mt}	${entry}"$'\n'
        done
        [[ -n "$records" ]] || continue
        while IFS= read -r stale; do
            [[ -n "$stale" ]] || continue
            rm -rf "$stale" 2>/dev/null && removed=$((removed + 1)) || true
        done < <(
            printf '%s' "$records" \
                | sort -t $'\t' -k1,1 -k2,2nr \
                | awk -F $'\t' -v keep="$keep" -v cutoff="$cutoff" '
                    $1 != prev { prev = $1; seen = 0 }
                    { seen++ }
                    seen > keep && $2 + 0 <= cutoff { print $3 }
                '
        )
    done
}

# Prunes stale `incremental/<crate>-<hash>` directories.
prune_incremental() {
    local profile_dir="$1" profile_name="$2"
    local inc_dir="$profile_dir/incremental"
    [[ -d "$inc_dir" ]] || return 0

    local records="" entry base prefix mt
    for entry in "$inc_dir"/*; do
        [[ -d "$entry" ]] || continue
        base=${entry##*/}
        [[ "$base" == *-* ]] || continue
        prefix=${base%-*}
        mt=$(recent_mtime "$entry")
        records+="${prefix}	${mt}	${entry}"$'\n'
    done
    [[ -n "$records" ]] || return 0

    local keep_main=4 keep_other=2
    if [[ "$profile_name" == release* ]]; then
        keep_main=2
        keep_other=1
    fi

    local stale
    while IFS= read -r stale; do
        [[ -n "$stale" ]] || continue
        rm -rf "$stale" 2>/dev/null && removed=$((removed + 1)) || true
    done < <(
        printf '%s' "$records" \
            | sort -t $'\t' -k1,1 -k2,2nr \
            | awk -F $'\t' -v keep_main="$keep_main" -v keep_other="$keep_other" -v cutoff="$cutoff" '
                $1 != prev { prev = $1; seen = 0 }
                {
                    seen++
                    lim = ($1 == "computer_link") ? keep_main : keep_other
                    if (seen > lim && $2 + 0 <= cutoff) print $3
                }
            '
    )
}

prune_profile() {
    local profile_dir="$1"
    local profile_name=${profile_dir##*/}
    [[ -d "$profile_dir" ]] || return 0
    if profile_locked "$profile_dir"; then
        return 0
    fi
    prune_build_units "$profile_dir" "$profile_name"
    prune_legacy_units "$profile_dir" "$profile_name"
    prune_incremental "$profile_dir" "$profile_name"
}

for target_dir in "${targets[@]}"; do
    [[ -d "$target_dir" ]] || continue
    for profile in debug release release-update ci; do
        prune_profile "$target_dir/$profile"
    done
done

if ((!quiet)); then
    echo "Pruned $removed stale build cache entries."
fi
