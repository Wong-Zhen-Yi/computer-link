"""Click interface and interactive shell for the Computer Link harness."""

from collections.abc import Callable
from contextvars import ContextVar
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shlex
import sys
from typing import Any

import click

from cli_anything.computer_link.core.performance import log_path, recent_samples
from cli_anything.computer_link.core.system import check
from cli_anything.computer_link.utils.computer_link_backend import (
    BackendError,
    capabilities,
    find_backend,
    run_backend,
)
from cli_anything.computer_link.utils.repl_skin import ReplSkin

# Set while the REPL dispatches a line, so a line can't open a nested REPL.
_IN_REPL: ContextVar[bool] = ContextVar("in_repl", default=False)


WINDOWS = os.name == "nt"


def split_line(line: str) -> list[str]:
    """Split a REPL line into arguments, keeping backslashes in Windows paths."""
    if not WINDOWS:
        return shlex.split(line)
    lexer = shlex.shlex(line, posix=True)
    lexer.whitespace_split = True
    lexer.escape = ""
    lexer.commenters = ""
    return list(lexer)


@dataclass(frozen=True)
class Options:
    """Options inherited by commands in a REPL session."""

    json_output: bool
    backend: str | None

    def report(self, collect: Callable[[], dict[str, Any]]) -> None:
        """Print a result or emit a structured operational error in JSON mode."""
        try:
            data = collect()
        except (BackendError, OSError, ValueError) as exc:
            if not self.json_output:
                raise click.ClickException(str(exc)) from exc
            click.echo(json.dumps({"error": str(exc)}))
            raise click.exceptions.Exit(1) from exc
        click.echo(json.dumps(data, indent=None if self.json_output else 2, allow_nan=False))


@click.group(invoke_without_command=True)
@click.option("--json", "json_output", is_flag=True, help="Print one compact JSON result per command.")
@click.option(
    "--backend", "program", envvar="COMPUTER_LINK_BACKEND", help="Computer Link executable."
)
@click.pass_context
def cli(ctx: click.Context, json_output: bool, program: str | None) -> None:
    """Inspect the local Computer Link installation."""
    ctx.obj = Options(json_output, program)
    if ctx.invoked_subcommand is None:
        if _IN_REPL.get():
            raise click.UsageError("Enter a command or use --help.")
        ctx.invoke(repl)


@cli.group()
def backend() -> None:
    """Inspect the native executable and its MCP metadata."""


@backend.command()
@click.pass_obj
def version(options: Options) -> None:
    """Show the version reported by the native executable."""
    options.report(lambda: {
        "version": run_backend(find_backend(options.backend), "--version").strip()
    })


@backend.command("capabilities")
@click.pass_obj
def capabilities_command(options: Options) -> None:
    """List the native MCP server metadata and tool schemas."""
    options.report(lambda: capabilities(find_backend(options.backend)))


@cli.group()
def performance() -> None:
    """Locate and read the native performance log."""


@performance.command()
@click.pass_obj
def path(options: Options) -> None:
    """Show where the backend keeps its local JSONL log."""
    options.report(lambda: {"path": str(log_path(find_backend(options.backend)))})


@performance.command()
@click.option("--limit", type=click.IntRange(min=1, max=10000), default=20, show_default=True)
@click.option(
    "--file", "source", type=click.Path(exists=True, dir_okay=False, path_type=Path),
    help="Read this JSONL file.",
)
@click.pass_obj
def recent(options: Options, limit: int, source: Path | None) -> None:
    """Show recent samples as JSON, oldest to newest."""
    def collect() -> dict[str, Any]:
        filename = source.resolve() if source else log_path(find_backend(options.backend))
        samples = recent_samples(filename, limit)
        return {"path": str(filename), "count": len(samples), "samples": samples}

    options.report(collect)


@cli.group()
def system() -> None:
    """Report what Computer Link needs on this computer."""


@system.command("check")
@click.option(
    "--strict", is_flag=True,
    help="Exit with status 2 when the check reports a problem.",
)
@click.pass_obj
def check_command(options: Options, strict: bool) -> None:
    """Run the native read-only setup check (cl config --check) and parse it."""
    result: dict[str, Any] = {}

    def collect() -> dict[str, Any]:
        result.update(check(find_backend(options.backend)))
        return result

    options.report(collect)
    if strict and not result.get("ready", True):
        raise click.exceptions.Exit(2)


@cli.command()
@click.pass_obj
def repl(options: Options) -> None:
    """Read commands interactively, or from stdin when piped."""
    if _IN_REPL.get():
        raise click.UsageError("Already inside the REPL.")
    interactive = sys.stdin.isatty() and sys.stdout.isatty() and not options.json_output
    # An empty history file keeps history in memory: the harness writes nothing.
    skin = ReplSkin("computer_link", version="0.1.0", history_file="") if interactive else None
    session = None
    if skin:
        skin.print_banner()
        session = skin.create_prompt_session()
        skin.help({
            "backend version": "Show the Computer Link version",
            "backend capabilities": "Inspect native MCP metadata",
            "performance path": "Locate the performance log",
            "performance recent": "Read the latest performance samples",
            "system check": "Report dependencies, encoders and setup state",
            "help [command]": "Show help for a command",
            "exit": "Close the REPL",
        })

    defaults = ["--json"] if options.json_output else []
    if options.backend:
        defaults.extend(["--backend", options.backend])

    # Piped input exits with the status of the last command that failed.
    status = 0
    while True:
        try:
            line = skin.get_input(session) if skin else input()
        except (EOFError, KeyboardInterrupt):
            break
        try:
            args = split_line(line)
        except ValueError as exc:
            click.echo(f"Error: {exc}", err=True)
            continue
        if args in (["exit"], ["quit"]):
            break
        if not args:
            continue
        if args[0] == "help":
            args = [*args[1:], "--help"]
        token = _IN_REPL.set(True)
        try:
            code = cli.main(
                [*defaults, *args], "cli-anything-computer-link", standalone_mode=False
            )
        except click.ClickException as exc:
            exc.show()
            code = exc.exit_code
        except click.Abort:
            click.echo("Aborted.", err=True)
            code = 1
        finally:
            _IN_REPL.reset(token)
        if isinstance(code, int) and code:
            status = code

    if skin:
        skin.print_goodbye()
    elif status:
        raise click.exceptions.Exit(status)


def main() -> None:
    """Entry point for the console script and Python module."""
    cli()


if __name__ == "__main__":
    main()
