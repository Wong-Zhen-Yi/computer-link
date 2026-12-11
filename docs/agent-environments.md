# Agent environments

How a coding agent (Claude Code, Codex, or a headless server) uses the user's
other computers as environments: pick one, run work on it, get results back.

## Audit

What existed at commit `34029f0`, before the work described in this document.

### What `list_devices` returns

`cl devices --json` and MCP `list_devices` print the same object, built by
`client::survey` and `client::devices_json`:

| Field | Source |
| --- | --- |
| `this_computer_commit` | The commit this build was made from |
| `devices[].name`, `os`, `address`, `online` | `tailscale status --json`: the user's own untagged devices that can host (no phones), plus saved LAN pairings. This computer isn't listed |
| `devices[].path` | `direct` or `relay …` from the same status, or `offline` |
| `devices[].computer_link` | A QUIC probe (`Request::Probe`, or `LanProbe` with a saved key), given 3 s: `hosting, ready`, `hosting, in a session`, `not hosting (…)` or `offline` |
| `devices[].commit` | The probe reply's `HostBuild` |

The probe reply also carries the host's monitors, remote-update and Choose
Monitor flags, which this list drops. Hardware (`hardware.rs`) is only sent on
the launcher's `Load` stream, and `budget.rs` is only read locally. An agent
choosing a computer sees its name and operating system, and nothing about what
it can do.

### The other MCP tools

| Tool | Returns | Implementation |
| --- | --- | --- |
| `list_monitors` | JSON screens | `displays::report` locally, or a probe |
| `send_files`, `get_files` | A line per item | `transfer::Target`, `sync::get_items` over QUIC |
| `sync_folder` | Changes, capped at 100 lines, and a summary | `sync::once` over QUIC |
| `run_command` | JSON: `exit_code`, `stdout`, `stderr`, truncation flags, `hint` | OpenSSH (`mcp/ssh.rs`) |
| `launch_app` | JSON: how it was started | `Request::Launch` to a host, else SSH |
| `start_session` | Text | A detached `cl connect` on this computer |
| `open_launcher` | Text | `launcher::open_detached` |

### How remote work is done

- **`run_command`** runs the `ssh` program against the device's Tailscale IP,
  in batch mode with `StrictHostKeyChecking=yes` and every kind of forwarding
  off. The command is one string for the account's login shell. The timeout
  defaults to 20 s and stops at 570 s (some agent notes say 120 s, which is out
  of date). On timeout the local `ssh` is killed and the remote command is left
  in an unknown state. Output keeps the first 8 KiB and last 24 KiB of each
  stream. On Windows, a command that mentions `.exe` without `&&`, a pipe or a
  wait is taken for a GUI launch and started through `schtasks` on the desktop,
  so its output is lost. `cl run` is the same without a timeout.
- **`sync_folder`** is a one-way mirror over the file-transfer QUIC connection.
  It compares size and modification time, skips links, and with `delete`
  removes what the source lacks, with no confirmation.
- **`send_files`** sends files with numbered names instead of replacing, and
  folders through the sync engine with SHA-256 checks.
- **`power`** (`cl power`, no MCP tool) sends `Request::Power` to the phone
  power agent or the host, which runs `systemctl`, `pmset`/`osascript` or
  `shutdown.exe`. Wake broadcasts a magic packet locally or from a relay host.

### Trust

The host answers a Tailscale address only when `tailscale whois` says it is an
untagged device of the host's own user. Such a device has full control: desktop,
files anywhere the account can write, `Launch`, power and process kill. A LAN
address needs a ticket or key that the host issued over Tailscale. `run_command`
doesn't use this at all: it reaches the same set of devices, but the login is
SSH's own. Nothing distinguishes an agent from its user, and nothing on the
agent's side limits which folders or actions it may use.

### Top five gaps

1. **No long work.** A command past its timeout is cut off with no way to find
   it again. On Windows, anything started over SSH, including with
   `Start-Process`, is killed when the connection ends (measured on Windows 11,
   build 26300).
2. **Devices are only names.** An agent can't ask for "a computer with NVENC,
   on mains power, with 50 GB free".
3. **No path for results.** Output is truncated at 32 KiB, and files come back
   only if the agent knows where the command put them.
4. **No guard rails.** A `delete` sync to the wrong folder, or a restart, runs
   as soon as an agent asks.
5. **Loopback services are out of reach.** A headless server bound to
   `127.0.0.1` on one computer can't be used from another without exposing it.

## Choosing a computer

`cl devices --json` and MCP `list_devices` add a `capabilities` object to each
device: `os`, `online`, `hosting`, `can_wake`, `display_available`, `cores`,
`on_battery`, `gpu` (names), `nvenc` and `free_disk_bytes`. Every field is
present. `null` means unknown, which isn't the same as no: the device is off,
isn't hosting, or runs a host from before this existed.

The host measures `cores`, `on_battery`, `gpu`, `nvenc` and `free_disk_bytes`
and appends them to its probe reply as an optional extension
(`proto::HostCapabilities`), so no request or reply variant changed and older
computers ignore it. GPUs and NVENC are looked up once per host process.
`can_wake` comes from this computer's launcher settings, so it is also known
for a computer that is off. On macOS `nvenc` is always false.

## Running long work

`cl job start <device> -- <command>` (MCP `start_job`) returns a job ID at once.
`status`, `logs` and `stop` (`job_status`, `job_logs`, `stop_job`) take that ID,
and `list` (`list_jobs`) shows the jobs this computer started.

| State | Meaning |
| --- | --- |
| `starting` | Asked for, but the answer was lost. `status` finds out |
| `running` | |
| `finished` | Ended by itself, with `exit_code` and `ended_at` |
| `stopped` | Ended by `stop` |
| `lost` | Gone without recording an end: the device restarted, or something killed it |

On the device, a job's files are in `jobs/<id>` in Computer Link's data folder:

| | Folder |
| --- | --- |
| Linux | `${XDG_DATA_HOME:-~/.local/share}/computer-link/jobs` |
| macOS | `~/Library/Application Support/computer-link/jobs` |
| Windows | `%APPDATA%\computer-link\data\jobs` |

They are the command, `output.log`, `exit` and the `out` folder. The command
gets `CL_JOB_ID` and `CL_JOB_OUT`. Nothing deletes them.

Limits:

- A job ID works only on the computer that started the job.
- On Windows a job runs in session 0, without a desktop, in Windows PowerShell
  whatever shell SSH uses.
- `stop` on Windows can miss a process whose parent has already ended. On Linux
  and macOS it misses one that moved itself to another process group.
- A Linux system whose `logind.conf` sets `KillUserProcesses=yes` (not the
  default on Debian and Ubuntu) ends jobs when the connection closes.
- Jobs don't keep their computer awake.
- PowerShell counts a program whose errors are redirected inside PowerShell
  (`2>&1`) as failed, so such a job can end with exit code 1. The log has both
  streams without that.

The launcher's **Jobs…** dialog shows the same jobs to the user, who can stop
them there.

## Getting results back

A job leaves results in `CL_JOB_OUT`: its own `out` folder, or the one given
with `--output`. `cl job pull <id>` (MCP `pull_job`) mirrors that folder here
over the file connection, so the device must be hosting. It is one-way. With
`--delete`, the command line lists the files that would go and asks (or takes
`--yes`), and the MCP tool needs `dry_run` or `confirm`. A missing output folder
is an error, never an empty one.

## Limits for agents

`agent-policy.json` in the data folder of the computer the agent runs on limits
the MCP tools, per device. The [README](../README.md#limiting-agents) has the
format.

| Tool | With `folders` | With `confirm` |
| --- | --- | --- |
| `start_job` | `cwd` is required; it and `output` must be inside one | Commands that look like a power action |
| `pull_job` | An output folder other than the job's own must be inside one | `delete` always needs `dry_run` or `confirm`, policy or not |
| `sync_folder` | `remote` is required and must be inside one | `delete`, except with `dry_run` |
| `send_files` | `to` is required and must be inside one | |
| `get_files` | Every path must be inside one | |
| `run_command`, `launch_app` | Refused | Commands that look like a power action |
| `start_forward` | Refused | |
| `power_device` | | `sleep`, `restart` and `shutdown` always need `confirm`, policy or not |

`list_devices`, `list_monitors`, `start_session`, `open_launcher`, `job_status`,
`job_logs`, `stop_job`, `list_jobs`, `list_forwards` and `stop_forward` aren't
limited.

It catches mistakes and doesn't contain a hostile agent. What a job does once
running isn't checked, `confirm` is the agent's word, and an agent with a
terminal can use `cl` or `ssh` directly. The trust model between computers is
unchanged.

## Reaching a server

`cl forward <device> <remote-port> [local-port]` makes a server on the device's
`127.0.0.1` reachable at this computer's `127.0.0.1`, such as a headless Budget
Terminal. It runs in the foreground until stopped. MCP `start_forward`
returns once the port is open, and keeps it open until `stop_forward` or until
the agent disconnects; `list_forwards` lists them.

- Both ends are loopback addresses, so neither network sees the port. Every
  program on this computer can use it, though, so the server still needs its own
  login if it has anything to protect from them.
- It reaches only the user's own untagged Tailscale computers, and only those
  with a working SSH login and a trusted host key.
- If `cl` is killed rather than stopped on macOS, its `ssh` keeps running.

## Power

MCP `power_device` takes `sleep`, `restart`, `shutdown` or `wake`. All but
`wake` need `confirm`. `wake` works only where `capabilities.can_wake` is true,
which means the user saved the device's MAC address in the launcher.

## Platforms

Any of Linux, Windows and macOS can be the computer an agent runs on or the one
that does the work. Both need OpenSSH. On the working
computer:

| | Linux | Windows | macOS |
| --- | --- | --- | --- |
| Job runs in | The account's shell | Windows PowerShell 5.1 | The account's shell |
| Detached by | `nohup setsid` | `Win32_Process.Create`, hidden | `nohup`, own process group |
| Stopped by | Signal to the process group | `taskkill /T /F` | Signal to the process group |
| `cl forward` needs | `sshd` | OpenSSH Server | Remote Login |
