# Computer Link harness tests

## Part 1: Test plan

- `test_core.py` covers backend selection, missing executables, nonzero exits,
  timeouts, and malformed MCP responses using synthetic inputs. It also covers
  JSONL order, limits, incomplete and malformed records, and absent files,
  plus parsing of a synthetic `cl config --check` report (statuses, hint
  lines) and rejection of empty reports or contradictory exit codes.
- `test_full_e2e.py` invokes the installed command for help, build and MCP
  metadata, and the performance reporting workflow. It requires an explicitly
  selected local Computer Link executable.
- The performance workflow resolves the native log location, then reads a
  temporary fixture with real-format performance data and writes a JSON report.
  It verifies the selected records and checks that the input stayed intact.
- The REPL workflow pipes commands into the installed entry point and checks
  that multiple commands share backend and output options.
- The system check workflow runs `system check` against the real binary with
  `HOME` and `XDG_*` pointed at a temp dir, so it reads no real install or MCP
  registration. It checks the JSON shape, that `ready`, the exit code and the
  problem list agree, that the empty home reports `Install` as a problem on
  Linux, and that `--strict` exits 2.
- Tests use local subprocesses and fixtures. They perform no MCP tool calls,
  discovery, desktop capture, service setup, or hardware operations.

## Part 2: Results

Run on 2026-12-04, Linux X11, Python 3.14.4 venv, Click 8.5.1, pytest 9.2.0,
backend `target/release/computer-link` (computer-link 0.1.0, built from
`26e4e11`), installed command forced with `CLI_ANYTHING_FORCE_INSTALLED=1`.

```
COMPUTER_LINK_TEST_BACKEND=../target/release/computer-link \
CLI_ANYTHING_FORCE_INSTALLED=1 python -m pytest cli_anything/computer_link/tests -q -s
[_resolve_cli] Using installed command: .../agent-harness/.venv/bin/cli-anything-computer-link
25 passed in 1.63s
```

- `test_core.py`: 19 passed.
- `test_full_e2e.py`: 6 passed (help, version and MCP catalog, JSON error
  exit, performance path and fixture report, piped REPL, system check).

The first run failed `test_default_repl_keeps_options_and_continues_after_usage_error`:
with Click 8.5 the REPL's manual `make_context`/`resolve_command` dispatch
lost the group name, so `backend version` became "No such command 'version'".
The REPL now dispatches each line through `cli.main(standalone_mode=False)`
with a context-variable guard against nested REPLs.
