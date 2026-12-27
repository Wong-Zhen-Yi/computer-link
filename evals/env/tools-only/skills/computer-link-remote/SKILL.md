---
name: computer-link-remote
description: Run commands, transfer files, sync folders, and manage power on the user's other devices through Computer Link.
---

# Computer Link: work on the user's other computers

Computer Link reaches the user's own devices on their Tailscale tailnet. Prefer the MCP tools; fall back to the `cl` CLI (on PATH, `~/.local/bin/cl`) when the MCP server isn't loaded or for features only the CLI has.

## 1. Find the device first

Call `mcp__computer-link__list_devices` (CLI: `cl devices`). Use the exact `name` it returns. Note for each device:

- `online` / `path`: offline devices can't run anything. For a sleeping machine, offer `cl power wake <MAC> [--via <online-host-on-same-LAN>]` (needs the wired adapter MAC; ask the user if unknown).
- `os`: decides the remote shell syntax (see §3).
- `computer_link`: `hosting, ready` is required for `send_files`, `sync_folder`, `start_session` and `cl power` (except wake). `run_command` needs only SSH, not hosting.
- `commit` vs `this_computer_commit`: if they differ and a Computer Link feature misbehaves, mention the version mismatch before debugging further.

## 2. Pick the tool

| Job | MCP tool | CLI |
|---|---|---|
| Run a shell command | `run_command` (device, command, `timeout_seconds` ≤120, optional `user`, `port`). On Windows, GUI-looking launches are trampolined onto the interactive desktop | plain `ssh` (no `cl` subcommand) |
| Launch a GUI app | `launch_app` (device, program, optional `args`) — prefers Computer Link hosting, SSH fallback | — |
| List monitors | `list_monitors` (optional `device`, `port`; omit device for this computer) | `cl monitors list [dev] [--json]` |
| Virtual displays | `virtual_display` (`action`: status/install/set_count/add/remove/set_gpu; optional `device`, `count`, `name`) | `cl monitors virtual …` |
| Copy files there | `send_files` (absolute paths, optional `to`) | `cl send <dev> <files> [--to DIR]` |
| Mirror a folder | `sync_folder` (`direction` push/pull, `dry_run`, `delete`, `exclude`) | `cl sync <dev> <local> [remote] [--pull] [--delete] [--watch]` |
| Remote desktop for the user | `start_session` (user watches; you can't see it; optional `monitor` index from `list_monitors`) | `cl connect` |
| Sleep/restart/shutdown/wake | — | `cl power sleep\|restart\|shutdown <dev>`, `cl power wake <MAC> [--via <host>]` |
| Call a registered linked app | — | `cl linked run --app <app> [--device <dev>]` (stdin in, exit 69 = no device) |

Rules:
- `send_files` can't send folders and never overwrites (it numbers copies). For a folder, or to update existing files, use `sync_folder`.
- Run `sync_folder` with `dry_run: true` first whenever `delete` is set or the destination already has files. Sync is one-way and overwrites destination changes.
- To get a result file back, `sync_folder` with `direction: "pull"` on its folder. There is no single-file pull.
- `power restart/shutdown/sleep` and `--delete` syncs affect the user's other machine: confirm first unless the user asked for exactly that.

## 3. Writing remote commands

- `run_command` is non-interactive SSH with a 120 s cap. No prompts, no `sudo` password, no TTY apps. For longer jobs, start them detached and poll: Linux/macOS `nohup cmd > ~/job.log 2>&1 &`; Windows `powershell -NoProfile -Command "Start-Process -WindowStyle Hidden ..."` writing to a log, then read the log with later calls.
- Windows OpenSSH defaults to `cmd.exe`. Wrap PowerShell explicitly: `powershell -NoProfile -Command "..."`. Quote paths with spaces. `%USERPROFILE%` in cmd, `$env:USERPROFILE` in PowerShell.
- Start with a cheap probe (`whoami && hostname`) on the first call to a device in a session.
- Report the exit code and the relevant stderr, not just stdout. Output can be truncated (`stdout_truncated`); redirect big output to a file and fetch it with a pull sync.
- Disregard the OpenSSH "post-quantum key exchange" warning in stderr; it isn't an error.

## 4. When `run_command` fails

`Permission denied (publickey,...)` or exit 255 means SSH isn't set up for this device, not that Computer Link is broken. The MCP tool uses the system SSH client config and has no key option, so:

1. Check `~/.ssh/config` for a `Host` entry matching the device name or Tailscale IP. Check `~/.ssh/` for a key meant for it (named like `<device>_ed25519`).
2. If a key exists but no entry, the fix is a config block. Ask the user for the remote login name if unknown (Windows accounts often differ from the Linux username, e.g. the Microsoft-account short name), then propose:
   ```
   Host <tailscale-ip> <device>
       User <remote-user>
       IdentityFile ~/.ssh/<device>_ed25519
       IdentitiesOnly yes
   ```
   Edit `~/.ssh/config` only with the user's go-ahead.
3. If there's no key, or the remote side doesn't accept it, the remote needs OpenSSH Server running and the public key in its authorized keys (on Windows admin accounts: `C:\ProgramData\ssh\administrators_authorized_keys`). That step happens on the remote machine: tell the user, or offer `start_session` so they can do it themselves.
4. Host key errors: never disable `StrictHostKeyChecking`. Ask the user to verify and accept the key.

Don't ask for or handle passwords in chat. If a sudo or login password is truly needed, use the harness's secret-request tool if available.

## 5. Stopping the local host

`cl host` has no stop subcommand. Hosting is `computer-link host --managed`, supervised by `computer-link background-host --login` from `~/.config/autostart/computer-link-host.desktop`. SIGTERM the supervisor; it takes the managed host down with it. Killing only the child leaves the supervisor to start another.

The launcher (`computer-link --skip-checks`) and `power-agent --background` are separate processes. The power agent keeps its own listener, so a closed host port does not mean the phone power service stopped. Autostart starts the host again at the next login unless that desktop file is hidden.

## 6. Done means

State which device ran what, the exit code, and the outcome. If anything was skipped because the device was offline or not hosting, say so.
