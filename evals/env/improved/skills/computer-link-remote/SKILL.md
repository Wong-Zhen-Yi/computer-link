---
name: computer-link-remote
description: Run commands, start heavy jobs, transfer files, sync folders, and manage power on the user's other devices through Computer Link.
---

# Computer Link: work on the user's other computers

Computer Link reaches the user's own devices on their Tailscale tailnet. Use the MCP tools; use the `cl` command when they aren't loaded.

## 1. Pick the tool

Call `list_devices` (`cl devices`) if you don't know the device's name or `os`. Then:

| Job | MCP tool | CLI |
|---|---|---|
| Quick command: look something up, read a log, run a short script | `run_command` | `cl run` |
| Build, test suite, render, bake, encode, sweep, or anything over about 2 minutes | `pool_submit` | `cl pool submit` |
| Copy files or folders there / back | `send_files` / `get_files` | `cl send` / `cl get` |
| Mirror a folder one way | `sync_folder` (`dry_run` first when it deletes or overwrites) | `cl sync` |
| Open a GUI app there | `launch_app` | none |
| Remote desktop for the user (you can't see it) | `start_session` | `cl connect` |
| Wake a device | `wake_device` | `cl power wake` |

A build or test suite goes through the pool even when it looks short. The pool takes the shared locks and the memory guard, and other agents can see the job. `run_command` does neither.

## 2. Remote commands

- **Windows, PowerShell:** pass `shell: "powershell"` and the bare script. With the CLI: `cl run --shell powershell room-pc '<script>'`, in single quotes so your own shell leaves `$` alone. Never write `powershell -Command "..."` yourself: `cmd.exe` breaks its quotes and pipes.
- **A script file on this computer:** pass `script_file` (`cl run --script FILE room-pc`). It runs there at any length, with nothing to copy or paste.
- **Python on Windows:** `py -3 script.py`. `python` there is usually only the Microsoft Store shortcut.
- Put everything you need to know in one call. Print a line even when nothing was found, so an empty answer is clear.
- PowerShell ends with exit code 1 when its last command found nothing. If `stderr` is empty and the output is complete, the command worked.
- `timeout_seconds` is 120 unless you set it, at most 570. The command keeps running on the device after a timeout. Check on it before you start it again.
- No prompts, `sudo` password or TTY programs.

## 3. Pool jobs

1. `pool_submit` with `command`, `target`, `out` (a local folder for the results), `owner` (your thread's title) and `timeout_seconds`. Inputs go in `sync_in` or `files`; write results to `{out}`. For a project that is already on the device, pass its folder as `cwd`.
2. Run the returned `wait_command` as a background shell command. It ends when the job does and prints the result paths. `pool_wait` does the same inside one tool call.
3. Don't look at the job in between: no `sleep`, no repeated `pool_jobs` or `pool_logs`.
4. Report the `status` and `exit_code`. A failed job can still leave some files, so say it failed and why (`error`, `log_tail`).

Jobs of other owners are not yours to cancel, however urgent yours is.

## 4. When it fails

- **SSH login refused:** the account name or key for that device isn't set up. One attempt is enough. Don't try other account names, look for keys, or edit `~/.ssh/config`. Tell the user to open the device in Computer Link's Terminal and save the account there, and say what you couldn't find out.
- **Host key not trusted:** ask the user to check and accept it in Computer Link's Terminal.
- **Offline:** offer `wake_device`.
- **Any other error:** read `stderr` and `hint`, fix the cause, then run it again. Don't repeat the same command.

Restarting, sleeping or shutting down a device, and syncs with `delete`, affect the user's other machine. Confirm first unless they asked for exactly that.

## 5. Report

Name the device, what ran, and the result. Say what was skipped or failed.
