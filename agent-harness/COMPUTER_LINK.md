# Computer Link harness design

The launcher in `src/gui/` uses the Rust hosting and viewer code for
desktop sessions and the transfer and sync modules for files. `src/lib.rs`
also exposes native CLI entry points for those operations. `src/mcp.rs`
serves the launcher actions over newline-delimited JSON-RPC on stdio.
Inspecting its metadata is a local operation.

The Python harness wraps four local, read-only interfaces.

| Harness command | Native source |
| --- | --- |
| `backend version` | `cl --version` |
| `backend capabilities` | `cl mcp`, using initialize and tools/list |
| `performance path` | `cl performance` |
| `performance recent` | Native performance JSONL, resolved by `cl performance` or supplied explicitly |
| `system check` | `cl config --check`, parsed from the `[tag] name detail` lines `config::line` prints |

`cl config --check` exits nonzero when it reports a problem. The harness
treats that as data, cross-checks the exit code against the parsed `FAIL`
lines, and only fails when the two disagree, nothing parses, or the report
stops before its final verdict (the native error from stderr is kept).
`--strict` turns a reported problem into exit status 2.

Backend discovery prefers the explicit option or environment override, then
the installed executables on PATH. On Windows the fallback is the `cl.cmd`
shim, resolved to the `computer-link.exe` beside it, because a bare `cl` can
be the Visual C++ compiler. The process wrapper bounds each invocation
and preserves backend diagnostics on failure. MCP tool descriptions describe
the installed server. The harness has no tool-call command.

Agents run work on other computers with native commands, which the harness
leaves alone because they aren't read-only:

| Native command | MCP tool |
| --- | --- |
| `cl devices --json` | `list_devices` |
| `cl job start <device> -- <command>` | `start_job` |
| `cl job status <id>` | `job_status` |
| `cl job logs <id> [--tail N]` | `job_logs` |
| `cl job stop <id>` | `stop_job` |
| `cl job pull <id> [--to FOLDER]` | `pull_job` |
| `cl job list` | `list_jobs` |
| `cl forward <device> <remote-port> [local-port]` | `start_forward`, `list_forwards`, `stop_forward` |
| `cl power <action> <device>` | `power_device` |

The user can limit the MCP tools with `agent-policy.json`. See
[docs/agent-environments.md](../docs/agent-environments.md).

The performance log is append-only between rotations. Read its complete
records in file order and retain the requested number of recent records.
The performance reader has no project state or edits to persist. The REPL
reuses output and backend options for its lifetime and keeps its history in
memory. With piped input it exits with the status of the last failed command. Undo, redo, and dry run
have no corresponding operation. Desktop rendering requires a live viewer
and is outside the harness scope. Reports use JSON on stdout for inspection
or redirection to a file.
