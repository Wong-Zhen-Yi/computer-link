"""Run the native Computer Link CLI and inspect its local MCP server."""

import json
import os
from pathlib import Path
import shutil
import subprocess
from typing import Any


class BackendError(RuntimeError):
    """A process or protocol failure in the native backend."""


# On Windows a bare `cl` can resolve to the Visual C++ compiler (`cl.exe`), so
# look only for the `cl.cmd` shim that Computer Link writes (README "Use").
COMMAND_SHIM = "cl.cmd" if os.name == "nt" else "cl"


def find_backend(program: str | None) -> Path:
    """Resolve an explicit executable or find the application on PATH."""
    for candidate in (program,) if program else ("computer-link", COMMAND_SHIM):
        if not (match := shutil.which(candidate)):
            continue
        found = Path(match).resolve()
        if program or candidate != "cl.cmd":
            return found
        # Computer Link writes `cl.cmd` next to the program; run that, and skip
        # any other tool's `cl.cmd`.
        if (program_file := found.with_name("computer-link.exe")).is_file():
            return program_file
    if program:
        raise BackendError(f"Computer Link executable not found: {program}")
    raise BackendError(
        "Install Computer Link or run cargo build --release in its checkout, "
        "then pass --backend or set COMPUTER_LINK_BACKEND to the executable."
    )


def run_backend(executable: Path, *args: str, stdin: str = "") -> str:
    """Run an explicit native subcommand and return its stdout."""
    result = run_backend_status(executable, *args, stdin=stdin)
    if result.returncode:
        detail = result.stderr.strip() or result.stdout.strip()
        raise BackendError(f"Computer Link exited with code {result.returncode}. {detail}".rstrip())
    return result.stdout


def run_backend_status(
    executable: Path, *args: str, stdin: str = "", timeout: float = 15
) -> subprocess.CompletedProcess:
    """Run a native subcommand and return the finished process, whatever its exit code."""
    try:
        return subprocess.run(
            [str(executable), *args],
            input=stdin,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise BackendError(f"Computer Link timed out running {' '.join(args)}.") from exc
    except OSError as exc:
        raise BackendError(f"Could not run {executable}: {exc}") from exc


def _mcp_result(line: str, request_id: int) -> dict[str, Any]:
    """Check a JSON-RPC response and extract the result object."""
    try:
        reply = json.loads(line)
    except ValueError as exc:
        raise BackendError("Computer Link returned invalid MCP JSON.") from exc
    if (
        not isinstance(reply, dict)
        or reply.get("jsonrpc") != "2.0"
        or type(reply.get("id")) is not int
        or reply["id"] != request_id
    ):
        raise BackendError(f"Unexpected MCP response for request {request_id}.")
    if "error" in reply:
        raise BackendError(f"Computer Link returned an MCP error: {reply['error']}")
    if not isinstance(reply.get("result"), dict):
        raise BackendError(f"Missing MCP result for request {request_id}.")
    return reply["result"]


def capabilities(executable: Path) -> dict[str, Any]:
    """Read server and tool metadata without invoking any MCP tool."""
    requests = [
        {
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "cli-anything-computer-link", "version": "0.1.0"},
            },
        },
        {"method": "notifications/initialized"},
        {"id": 2, "method": "tools/list"},
    ]
    wire = "".join(json.dumps({"jsonrpc": "2.0", **item}) + "\n" for item in requests)
    lines = run_backend(executable, "mcp", stdin=wire).splitlines()
    if len(lines) != 2:
        raise BackendError(f"Expected two MCP replies, received {len(lines)}.")
    server = _mcp_result(lines[0], 1)
    tools = _mcp_result(lines[1], 2).get("tools")
    if not isinstance(server.get("serverInfo"), dict) or not isinstance(tools, list):
        raise BackendError("Computer Link did not return server and tool metadata.")
    return {**server, "tools": tools}
