"""Run Computer Link's read-only setup check and parse its report."""

from pathlib import Path
import re
from typing import Any

from cli_anything.computer_link.utils.computer_link_backend import BackendError, run_backend_status

# `cl config` prints `[{tag}] {name:<18} {detail}` (src/config.rs, `line`).
STATUS_BY_TAG = {" ok ": "ok", "    ": "note", "warn": "warning", "FAIL": "problem"}
_ITEM = re.compile(r"^\[(?P<tag> ok |    |warn|FAIL)\] (?P<name>.{18}) ?(?P<detail>.*)$")
_CONTINUATION = "       "

# The verdict a finished report ends with (src/config.rs, `run`).
READY_VERDICT = "Computer Link is ready"
PROBLEM_VERDICT = "needs attention:"

# GStreamer probing and the Tailscale query normally finish in a few seconds.
CHECK_TIMEOUT = 60


def parse_check(stdout: str) -> list[dict[str, Any]]:
    """Turn the check report into items, attaching indented hint lines to their item."""
    items: list[dict[str, Any]] = []
    for line in stdout.splitlines():
        if match := _ITEM.match(line):
            items.append({
                "status": STATUS_BY_TAG[match["tag"]],
                "name": match["name"].strip(),
                "detail": match["detail"].strip(),
                "notes": [],
            })
        elif line.startswith(_CONTINUATION) and line.strip() and items:
            items[-1]["notes"].append(line.strip())
    return items


def check(executable: Path) -> dict[str, Any]:
    """Run `cl config --check`, which reports without changing the system."""
    result = run_backend_status(executable, "config", "--check", timeout=CHECK_TIMEOUT)
    items = parse_check(result.stdout)
    if not items:
        detail = result.stderr.strip() or result.stdout.strip()
        raise BackendError(f"Computer Link printed no check results. {detail}".rstrip())
    # A finished report ends with a verdict, on stdout when ready and on stderr
    # otherwise. Without one the check stopped early, and stderr says why.
    if READY_VERDICT not in result.stdout and PROBLEM_VERDICT not in result.stderr:
        detail = result.stderr.strip()
        raise BackendError(
            f"Computer Link's check stopped early with code {result.returncode}. {detail}".rstrip()
        )
    problems = [item["name"] for item in items if item["status"] == "problem"]
    warnings = [item["name"] for item in items if item["status"] == "warning"]
    if bool(result.returncode) != bool(problems):
        raise BackendError(
            f"Computer Link exited with code {result.returncode}, "
            f"which disagrees with its {len(problems)} reported problem(s)."
        )
    return {
        "ready": not problems,
        "exit_code": result.returncode,
        "problems": problems,
        "warnings": warnings,
        "items": items,
    }
