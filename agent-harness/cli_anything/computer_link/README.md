# cli-anything-computer-link

A CLI-Anything harness that lets agents inspect a local Computer Link
installation through the native `computer-link` (`cl`) executable. Every
command is read-only: it starts no desktop session, file transfer, host or
MCP tool call, and changes no system setting.

## Install

Build Computer Link first (`cargo build --release` in the repository root),
then install the harness into a virtual environment:

```sh
cd agent-harness
python3 -m venv .venv
.venv/bin/pip install -e '.[test]'
```

The harness finds the backend from `--backend`, then `COMPUTER_LINK_BACKEND`,
then `computer-link` or `cl` on `PATH` (`cl.cmd` on Windows, so the Visual C++
compiler is never picked up).

## Usage

```sh
cli-anything-computer-link [--json] [--backend PATH] COMMAND
cli-anything-computer-link             # interactive REPL
```

`--json` prints one compact JSON object per command. Without it the output is
indented JSON. Operational errors print `{"error": "..."}` in JSON mode and
exit with status 1.

## Commands

| Command | What it does | Native source |
| --- | --- | --- |
| `backend version` | Version string of the executable | `cl --version` |
| `backend capabilities` | MCP server info and tool schemas, without calling any tool | `cl mcp` (`initialize`, `tools/list`) |
| `performance path` | Location of the local performance log | `cl performance` |
| `performance recent [--limit N] [--file PATH]` | Last N complete samples, oldest first | the performance JSONL |
| `system check [--strict]` | Parsed setup report: dependencies, encoders, Tailscale, LAN, install, MCP registration | `cl config --check` |
| `repl` | Read commands interactively or from piped stdin | — |

In the REPL, `help` lists the commands and `help COMMAND` shows one command's
options. History stays in memory. With piped stdin the REPL keeps going after
a failed command and exits with the status of the last one that failed.

`system check` returns `ready`, `exit_code`, `problems`, `warnings` and
`items` (each with `status` of `ok`, `note`, `warning` or `problem`, plus
`name`, `detail` and hint `notes`). A reported problem is not a harness error;
add `--strict` to exit with status 2 when there is one.

## Examples

```sh
cli-anything-computer-link --json backend version
cli-anything-computer-link --json backend capabilities | jq '.tools[].name'
cli-anything-computer-link --json performance recent --limit 5
cli-anything-computer-link --json system check | jq '.problems'
printf 'backend version\nsystem check\n' | cli-anything-computer-link --json
```

## Tests

```sh
COMPUTER_LINK_TEST_BACKEND=../target/release/computer-link \
CLI_ANYTHING_FORCE_INSTALLED=1 .venv/bin/python -m pytest cli_anything/computer_link/tests -v -s
```

See `tests/TEST.md` for the plan and latest results.
