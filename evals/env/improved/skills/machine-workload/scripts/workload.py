"""Inspect Linux host pressure or run one foreground job under the shared lock."""

import argparse
import fcntl
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

LOCK = Path(
    os.getenv("ASSET_GALLERY_LOCK") or Path.home() / ".local/share/Alterra/heavy.lock"
)
MIB = 1024 * 1024


def memory_mib():
    for line in Path("/proc/meminfo").read_text().splitlines():
        if line.startswith("MemAvailable:"):
            return int(line.split()[1]) // 1024
    raise RuntimeError("MemAvailable unavailable")


def gpu():
    if not shutil.which("nvidia-smi"):
        return None
    try:
        return subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=name,utilization.gpu,memory.free",
                "--format=csv",
            ],
            text=True,
            timeout=4,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return None


def split_lock():
    legacy = Path.home() / ".local/share/Alterra/.heavy.lock"
    return (
        LOCK == legacy.with_name("heavy.lock")
        and legacy.exists()
        and (not LOCK.exists() or not LOCK.samefile(legacy))
    )


def status():
    pressure = {}
    for resource in ("cpu", "memory", "io"):
        path = Path("/proc/pressure") / resource
        if path.exists():
            pressure[resource] = path.read_text().splitlines()
    busy = False
    if LOCK.exists():
        with LOCK.open("rb") as handle:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                busy = True
    print(
        json.dumps(
            {
                "lock": str(LOCK),
                "busy": busy,
                "split_lock": split_lock(),
                "available_mib": memory_mib(),
                "cwd_disk_free_mib": shutil.disk_usage(".").free // MIB,
                "cpu_count": os.cpu_count(),
                "load": os.getloadavg(),
                "pressure": pressure,
                "nvidia": gpu(),
            },
            indent=2,
        )
    )


def run(args):
    command = args.command
    if command[:1] == ["--"]:
        command = command[1:]
    if not command or min(args.wait, args.min_free_mib, args.min_disk_mib) < 0:
        raise SystemExit("Supply nonnegative limits and a foreground command after --")
    if os.getenv("AGENT_HEAVY_JOB"):
        raise SystemExit("Nested workload runner refused")
    if split_lock():
        raise SystemExit("Conflicting heavy.lock and .heavy.lock paths")
    LOCK.parent.mkdir(parents=True, exist_ok=True)
    with LOCK.open("ab") as handle:
        end = time.monotonic() + args.wait
        while True:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                remaining = end - time.monotonic()
                if remaining <= 0:
                    raise SystemExit(f"Busy: {LOCK}")
                time.sleep(min(0.25, remaining))
        # Capacity can change while another build holds the lock.
        free = memory_mib()
        disk = shutil.disk_usage(".").free // MIB
        if free < args.min_free_mib or disk < args.min_disk_mib:
            raise SystemExit(
                f"Insufficient capacity: {free} MiB RAM, {disk} MiB disk available"
            )
        os.environ["AGENT_HEAVY_JOB"] = str(LOCK)
        os.set_inheritable(handle.fileno(), True)
        os.execvp(command[0], command)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("status")
    job = commands.add_parser("run")
    job.add_argument(
        "--wait", type=int, default=0, help="Maximum seconds to wait for the lock"
    )
    job.add_argument("--min-free-mib", type=int, required=True)
    job.add_argument("--min-disk-mib", type=int, default=0)
    job.add_argument("command", nargs=argparse.REMAINDER)
    options = parser.parse_args()
    if not sys.platform.startswith("linux"):
        parser.error("This helper requires Linux")
    if options.action == "status":
        status()
    else:
        run(options)
