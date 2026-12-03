"""Read Computer Link's local performance samples."""

from collections import deque
import json
from pathlib import Path
from typing import Any

from cli_anything.computer_link.utils.computer_link_backend import BackendError, run_backend


def log_path(executable: Path) -> Path:
    """Ask Computer Link where it keeps its local performance log."""
    path = Path(run_backend(executable, "performance").rstrip("\r\n"))
    if not path.is_absolute() or path.name != "performance.jsonl":
        raise BackendError("Computer Link did not return an absolute performance log path.")
    return path


def _invalid_constant(value: str) -> None:
    raise ValueError(f"Invalid JSON constant {value}")


def recent_samples(path: Path, limit: int) -> list[dict[str, Any]]:
    """Return up to limit complete samples in file order."""
    records: deque[dict[str, Any]] = deque(maxlen=limit)
    try:
        with path.open("rb") as log:
            for number, line in enumerate(log, start=1):
                # A running viewer can be midway through appending the final record.
                if not line.endswith(b"\n"):
                    break
                try:
                    record = json.loads(line, parse_constant=_invalid_constant)
                    if not isinstance(record, dict):
                        raise ValueError("expected a JSON object")
                    # Detect numbers that parsed to infinity (for example 1e999).
                    json.dumps(record, allow_nan=False)
                except (ValueError, RecursionError) as exc:
                    raise ValueError(
                        f"{path}, line {number}: invalid performance record ({exc})"
                    ) from exc
                records.append(record)
    except FileNotFoundError:
        return []
    return list(records)
