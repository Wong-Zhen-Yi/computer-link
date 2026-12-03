---
name: cli-anything-computer-link
description: >-
  Read-only inspection of a local Computer Link (cl) remote desktop install:
  version, MCP tool catalog, performance samples, and the parsed setup check
  (dependencies, encoders, Tailscale, LAN, install state). Use when an agent
  needs Computer Link status as JSON without starting sessions or changing setup.
---

# cli-anything-computer-link

Wraps the native `computer-link` (`cl`) executable. Every command is
read-only: it opens no desktop session or file transfer, calls no MCP tool,
and changes no system setting. To act on devices (send files, start a
session, run commands), use Computer Link's own MCP server instead.

## Installation

```bash
pip install -e /path/to/computer-link/agent-harness
```

Prerequisites: Python 3.10+ and a built or installed Computer Link
executable. The harness uses `--backend PATH`, then `COMPUTER_LINK_BACKEND`,
then `computer-link` or `cl` on `PATH`.

## Commands

| Command | Result |
|---------|--------|
| `backend version` | `{"version": "computer-link 0.1.0"}` |
| `backend capabilities` | MCP `serverInfo`, `capabilities` and `tools` (names, descriptions, input schemas) |
| `performance path` | `{"path": ".../computer-link/performance.jsonl"}` |
| `performance recent [--limit N] [--file PATH]` | `{"path", "count", "samples": [...]}`, oldest first, partial last line skipped |
| `system check [--strict]` | `{"ready", "exit_code", "problems", "warnings", "items": [{"status", "name", "detail", "notes"}]}` |
| `repl` (default with no command) | Interactive shell, or one command per line from piped stdin |

`status` is `ok`, `note`, `warning` or `problem`. A reported problem is data,
not an error: the command still exits 0 unless `--strict` is given (exit 2).

## Examples

```bash
cli-anything-computer-link --json backend version
cli-anything-computer-link --json backend capabilities
cli-anything-computer-link --json performance recent --limit 10
cli-anything-computer-link --json system check
printf 'backend version\nsystem check\n' | cli-anything-computer-link --json
```

## For AI agents

1. Always pass `--json`; each command prints one JSON object on stdout.
2. Exit 1 with `{"error": "..."}` means the backend is missing, timed out or
   returned malformed output.
3. `system check` reflects the account it runs under (`HOME`, `XDG_*`).
4. Don't run `cl config` without `--check` or restart the host on the user's
   behalf: a restart ends any live remote desktop session.
