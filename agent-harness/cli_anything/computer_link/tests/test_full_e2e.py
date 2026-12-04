"""Exercise the installed harness against a local Computer Link executable."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest


def _resolve_cli(name: str) -> list[str]:
    if path := shutil.which(name):
        print(f"[_resolve_cli] Using installed command: {path}")
        return [path]
    if os.environ.get("CLI_ANYTHING_FORCE_INSTALLED") == "1":
        raise RuntimeError(f"{name} is missing. Install the harness in your virtual environment.")
    return [sys.executable, "-m", "cli_anything.computer_link"]


@pytest.fixture
def native() -> Path:
    program = os.environ.get("COMPUTER_LINK_TEST_BACKEND")
    if not program:
        pytest.fail("Set COMPUTER_LINK_TEST_BACKEND to an authorized local Computer Link binary.")
    executable = Path(program).resolve()
    if not executable.is_file():
        pytest.fail(f"Local Computer Link test executable is missing: {executable}")
    return executable


class TestCLISubprocess:
    CLI_BASE = _resolve_cli("cli-anything-computer-link")

    def _run(self, *args: str, stdin: str = "", check: bool = True) -> subprocess.CompletedProcess:
        return subprocess.run(
            [*self.CLI_BASE, *args], input=stdin, encoding="utf-8",
            capture_output=True, check=check, timeout=20,
        )

    def test_help(self):
        help_text = self._run("--help").stdout
        assert "--backend" in help_text
        assert "--json" in help_text
        assert "performance" in help_text

    def test_native_version_and_mcp_catalog(self, native):
        args = ("--json", "--backend", str(native), "backend")
        version = json.loads(self._run(*args, "version").stdout)["version"]
        catalog = json.loads(self._run(*args, "capabilities").stdout)
        server = catalog["serverInfo"]
        assert server["name"] == "computer-link"
        assert version.split(" ", 1)[1] == server["version"]
        tool_by_name = {tool["name"]: tool for tool in catalog["tools"]}
        assert tool_by_name["list_devices"]["inputSchema"]["type"] == "object"
        assert tool_by_name["start_session"]["description"]

    def test_json_operational_error_has_nonzero_exit(self, tmp_path):
        result = self._run(
            "--json", "--backend", str(tmp_path / "missing"), "backend", "version",
            check=False,
        )
        assert result.returncode == 1
        assert "not found" in json.loads(result.stdout)["error"]

    def test_native_performance_path_and_fixture_report(self, native, tmp_path, monkeypatch):
        monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
        args = ("--json", "--backend", str(native), "performance")
        native_path = Path(json.loads(self._run(*args, "path").stdout)["path"])
        assert native_path.is_absolute()
        assert native_path.name == "performance.jsonl"

        # Linux honors isolated XDG_DATA_HOME. On other platforms use a fixture
        # path explicitly, avoiding any writes to native application data.
        if sys.platform == "linux":
            assert native_path == tmp_path / "computer-link" / "performance.jsonl"
            fixture = native_path
            fixture.parent.mkdir()
            source = ()
        else:
            fixture = tmp_path / "performance.jsonl"
            source = ("--file", str(fixture))
        sample = {
            "build": "0.1.0 (abcdef0)",
            "received_fps": 60.0,
            "video_mbit_per_sec": 12.0,
            "rtt_ms": 9.0,
            "frame_jitter_avg_ms": 1.0,
            "frame_jitter_max_ms": 3.0,
        }
        rows = [{**sample, "rtt_ms": 8.0}, sample]
        contents = "".join(json.dumps(row) + "\n" for row in rows).encode("utf-8")
        fixture.write_bytes(contents)
        report = tmp_path / "report.json"
        report.write_text(self._run(*args, "recent", *source, "--limit", "1").stdout, encoding="utf-8")
        assert json.loads(report.read_text(encoding="utf-8")) == {
            "path": str(fixture.resolve()), "count": 1, "samples": [sample],
        }
        assert fixture.read_bytes() == contents
        print(f"Performance report: {report}")

    def test_default_repl_keeps_options_and_reports_usage_errors(self, native):
        result = self._run(
            "--json", "--backend", str(native),
            stdin="backend version\n--json\nrepl\nperformance path\nexit\n",
            check=False,
        )
        assert result.returncode == 2
        version, path = [json.loads(line) for line in result.stdout.splitlines()]
        assert "version" in version
        assert Path(path["path"]).name == "performance.jsonl"
        assert "Enter a command" in result.stderr
        assert "Already inside the REPL" in result.stderr

    def test_piped_repl_exits_with_failing_command_status(self, tmp_path):
        result = self._run(
            "--json", "--backend", str(tmp_path / "missing"),
            stdin="backend version\nexit\n", check=False,
        )
        assert result.returncode == 1
        assert "not found" in json.loads(result.stdout)["error"]

    def test_piped_repl_keeps_strict_check_status(self, native, tmp_path, monkeypatch):
        monkeypatch.setenv("HOME", str(tmp_path))
        for name in ("DATA", "CONFIG", "CACHE", "STATE"):
            monkeypatch.setenv(f"XDG_{name}_HOME", str(tmp_path / name.lower()))
        result = self._run(
            "--json", "--backend", str(native),
            stdin="system check --strict\nbackend version\n", check=False,
        )
        check = json.loads(result.stdout.splitlines()[0])
        assert result.returncode == (2 if check["problems"] else 0)

    def test_repl_help_lists_commands(self, native):
        result = self._run("--backend", str(native), stdin="help\nhelp system\n")
        assert "performance" in result.stdout
        assert "check" in result.stdout
        assert "No such command" not in result.stderr

    def test_native_system_check_in_isolated_home(self, native, tmp_path, monkeypatch):
        # `cl config --check` changes nothing; isolating HOME and XDG keeps it
        # from even reading the real install, MCP registrations or caches.
        monkeypatch.setenv("HOME", str(tmp_path))
        for name in ("DATA", "CONFIG", "CACHE", "STATE"):
            monkeypatch.setenv(f"XDG_{name}_HOME", str(tmp_path / name.lower()))
        args = ("--json", "--backend", str(native), "system", "check")
        result = json.loads(self._run(*args).stdout)
        names = {item["name"] for item in result["items"]}
        assert "Tailscale" in names
        assert set(result) == {"ready", "exit_code", "problems", "warnings", "items"}
        assert result["ready"] == (result["exit_code"] == 0) == (not result["problems"])
        if sys.platform == "linux":
            # The isolated home has no per-user install, so the check must flag it.
            assert "Install" in result["problems"]
        assert {item["status"] for item in result["items"]} <= {"ok", "note", "warning", "problem"}

        strict = self._run(*args, "--strict", check=False)
        assert strict.returncode == (2 if result["problems"] else 0)
        assert json.loads(strict.stdout)["problems"] == result["problems"]
