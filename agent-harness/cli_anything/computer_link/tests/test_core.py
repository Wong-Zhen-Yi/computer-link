"""Unit tests for executable discovery and native output parsing."""

import json
from pathlib import Path
import subprocess

import pytest

from cli_anything.computer_link.core import system
from cli_anything.computer_link.core.performance import recent_samples
from cli_anything.computer_link.utils import computer_link_backend as backend


def test_backend_prefers_explicit_executable(monkeypatch):
    monkeypatch.setattr(backend.shutil, "which", lambda name: str(Path("bin") / name))
    assert backend.find_backend("custom").name == "custom"
    assert backend.find_backend(None).name == "computer-link"


def test_invalid_override_does_not_fall_back(monkeypatch):
    monkeypatch.setattr(backend.shutil, "which", lambda name: None if name == "bad" else name)
    with pytest.raises(backend.BackendError, match="not found: bad"):
        backend.find_backend("bad")


def test_missing_backend_reports_install_instructions(monkeypatch):
    monkeypatch.setattr(backend.shutil, "which", lambda name: None)
    with pytest.raises(backend.BackendError, match="cargo build --release"):
        backend.find_backend(None)


def test_nonzero_exit_preserves_stderr(monkeypatch):
    def run(args, **kwargs):
        assert args == ["computer-link", "performance"]
        return subprocess.CompletedProcess(args, 2, "", "fixture error\n")

    monkeypatch.setattr(backend.subprocess, "run", run)
    with pytest.raises(backend.BackendError, match="code 2.*fixture error"):
        backend.run_backend(Path("computer-link"), "performance")


def test_timeout_reports_native_command(monkeypatch):
    def run(args, **kwargs):
        raise subprocess.TimeoutExpired(args, kwargs["timeout"])

    monkeypatch.setattr(backend.subprocess, "run", run)
    with pytest.raises(backend.BackendError, match="timed out running mcp"):
        backend.run_backend(Path("computer-link"), "mcp")


@pytest.mark.parametrize(
    ("line", "message"),
    [
        ("not JSON", "invalid MCP JSON"),
        ('{"jsonrpc":"2.0","id":2,"result":{}}', "Unexpected MCP response"),
        ('{"jsonrpc":"2.0","id":1,"error":{"code":-1}}', "returned an MCP error"),
        ('{"jsonrpc":"2.0","id":1,"result":[]}', "Missing MCP result"),
    ],
)
def test_invalid_mcp_response_fails(line, message):
    with pytest.raises(backend.BackendError, match=message):
        backend._mcp_result(line, 1)


def test_recent_samples_limits_records_and_ignores_partial_append(tmp_path):
    path = tmp_path / "performance.jsonl"
    rows = [{"received_fps": number} for number in (45.0, 55.0, 60.0)]
    path.write_text("".join(json.dumps(row) + "\n" for row in rows) + '{"rtt', encoding="utf-8")
    assert recent_samples(path, 2) == rows[-2:]


@pytest.mark.parametrize("invalid", ["broken", "[]", '{"rtt_ms":NaN}', '{"rtt_ms":1e999}'])
def test_complete_malformed_record_reports_line_number(tmp_path, invalid):
    path = tmp_path / "performance.jsonl"
    path.write_text("{}\n" + invalid + "\n", encoding="utf-8")
    with pytest.raises(ValueError, match="line 2: invalid performance record"):
        recent_samples(path, 1)


def test_missing_native_log_has_no_samples(tmp_path):
    assert recent_samples(tmp_path / "performance.jsonl", 20) == []


CHECK_REPORT = """Checking what Computer Link needs on this computer. Nothing will be changed.

[ ok ] Desktop session    X11 (:0.0)
[    ] Video encoders     x264 (software) (x264enc)
[ ok ] Tailscale          signed in as fixture (100.64.0.1)
       Sign in to the same Tailscale account on your other computers.
[FAIL] Install            needs to install a per-user copy
[warn] Codex              Computer Link's MCP server is not registered
"""


def test_parse_check_reads_statuses_and_hints():
    items = system.parse_check(CHECK_REPORT)
    assert [(item["status"], item["name"]) for item in items] == [
        ("ok", "Desktop session"),
        ("note", "Video encoders"),
        ("ok", "Tailscale"),
        ("problem", "Install"),
        ("warning", "Codex"),
    ]
    assert items[2]["detail"] == "signed in as fixture (100.64.0.1)"
    assert items[2]["notes"] == ["Sign in to the same Tailscale account on your other computers."]
    assert items[0]["notes"] == []


def _fake_status(monkeypatch, code, stdout, stderr=""):
    def run(executable, *args, **kwargs):
        assert args == ("config", "--check")
        return subprocess.CompletedProcess([str(executable), *args], code, stdout, stderr)

    monkeypatch.setattr(system, "run_backend_status", run)


def test_check_summarizes_problems_and_warnings(monkeypatch):
    _fake_status(monkeypatch, 1, CHECK_REPORT, "needs attention: Install")
    result = system.check(Path("computer-link"))
    assert result["ready"] is False
    assert result["exit_code"] == 1
    assert result["problems"] == ["Install"]
    assert result["warnings"] == ["Codex"]
    assert len(result["items"]) == 5


def test_check_rejects_empty_report(monkeypatch):
    _fake_status(monkeypatch, 1, "", "unrecognized option --check")
    with pytest.raises(backend.BackendError, match="no check results.*unrecognized"):
        system.check(Path("computer-link"))


def test_check_rejects_exit_code_that_contradicts_report(monkeypatch):
    _fake_status(monkeypatch, 0, CHECK_REPORT + "\nComputer Link is ready.\n")
    with pytest.raises(backend.BackendError, match="disagrees"):
        system.check(Path("computer-link"))


def test_check_reports_native_error_when_report_stops_early(monkeypatch):
    partial = "[ ok ] Desktop session    X11 (:0.0)\n[FAIL] Install            missing\n"
    _fake_status(monkeypatch, 1, partial, "[ERROR] invalid Computer Link host settings\n")
    with pytest.raises(backend.BackendError, match="stopped early.*invalid Computer Link host"):
        system.check(Path("computer-link"))


def test_windows_cl_fallback_uses_computer_link_shim(monkeypatch, tmp_path):
    (tmp_path / "computer-link.exe").write_text("")
    found = {"cl.cmd": str(tmp_path / "cl.cmd"), "cl": r"C:\VS\cl.exe"}
    monkeypatch.setattr(backend, "COMMAND_SHIM", "cl.cmd")
    monkeypatch.setattr(backend.shutil, "which", found.get)
    assert backend.find_backend(None) == (tmp_path / "computer-link.exe").resolve()


def test_repl_splits_windows_paths_literally(monkeypatch):
    from cli_anything.computer_link import computer_link_cli as cli

    monkeypatch.setattr(cli, "WINDOWS", True)
    assert cli.split_line(r'performance recent --file C:\Users\Sam\p.jsonl') == [
        "performance", "recent", "--file", r"C:\Users\Sam\p.jsonl",
    ]
    assert cli.split_line(r'--backend "C:\Program Files\cl\computer-link.exe"') == [
        "--backend", r"C:\Program Files\cl\computer-link.exe",
    ]


def test_repl_skin_can_keep_history_in_memory(tmp_path, monkeypatch):
    from cli_anything.computer_link.utils.repl_skin import ReplSkin

    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setattr(Path, "home", lambda: tmp_path)
    skin = ReplSkin("computer_link", history_file="")
    pytest.importorskip("prompt_toolkit")
    from prompt_toolkit.history import InMemoryHistory
    assert isinstance(skin.create_prompt_session().history, InMemoryHistory)
    assert list(tmp_path.iterdir()) == []


def test_repl_keeps_hash_in_windows_paths(monkeypatch):
    from cli_anything.computer_link import computer_link_cli as cli

    monkeypatch.setattr(cli, "WINDOWS", True)
    assert cli.split_line(r"performance recent --file C:\d\#1.jsonl")[-1] == r"C:\d\#1.jsonl"


def test_windows_cl_shim_without_computer_link_beside_it_is_ignored(monkeypatch, tmp_path):
    monkeypatch.setattr(backend, "COMMAND_SHIM", "cl.cmd")
    monkeypatch.setattr(backend.shutil, "which", {"cl.cmd": str(tmp_path / "cl.cmd")}.get)
    with pytest.raises(backend.BackendError, match="cargo build --release"):
        backend.find_backend(None)
