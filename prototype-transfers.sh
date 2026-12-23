#!/bin/bash
# PROTOTYPE, throwaway: builds this branch and opens the launcher with the
# File transfers card variants. Quit the normal launcher first, or this only
# brings the open one forward. Usage: ./prototype-transfers.sh [A|B|C]
set -e
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$PWD/target"
cargo build --release
# Run a copy, so a background self-update can't replace the build.
cp target/release/computer-link /tmp/computer-link-prototype
COMPUTER_LINK_SKIP_CHECKS=1 COMPUTER_LINK_PROTOTYPE="transfers:${1:-A}" \
  exec /tmp/computer-link-prototype gui --foreground
