# Security & Trust Model

Computer Link is built for connecting **your own computers** on a personal Tailscale network (tailnet). This document explains who can access a hosting computer, what setup changes on your machine, and how to limit or revoke access.

## Who Can Connect

### 1. Same Tailscale User (Full Control)
When Computer Link is hosting, it authenticates incoming Tailscale peers via `tailscale whois`:

- Only **untagged** devices signed in as the **exact same Tailscale user** as the host are accepted.
- Tagged devices and other users on a shared tailnet are refused.
- An authorized same-user device has **full user-level control** of the host:
  - Interactive desktop control (screen, audio, keyboard, mouse, gamepads) and interactive terminal shells
  - File transfer and 1-to-1 folder sync (read/write/delete anywhere the host OS user can write)
  - Remote power actions (sleep, restart, shut down) and Wake-on-LAN relay
  - Remote updates (`cl update`)

> [!IMPORTANT]
> Do not install Computer Link as a host on a machine if you share your Tailscale user login with someone else, or if you do not trust every device signed in to that Tailscale account.

### 2. Opt-in Per-Device Approval
If you want an explicit allowlist on top of same-user Tailscale authentication, enable **Require per-device approval** in **Settings → Hosting** or run:

```sh
cl trust require on
```

When enabled:
- Incoming Tailscale peers (for desktop, files, terminal, and the phone power panel) must be approved in `trusted-devices.json` before they can connect.
- Unapproved devices are refused with instructions and appear under **Pending approval** in **Settings → Hosting** and `cl trust list`.
- Approve a device with **Approve** in Settings or `cl trust approve <device>`.
- Revoke a device anytime with **Revoke** in Settings or `cl trust revoke <device>`. Revoking also removes that device's saved LAN pairing from `lan-host.json`.
- Saved LAN keys are also checked against the approved list when per-device approval is enabled.

### 3. Saved LAN Keys (Direct Local Network)
When two of your devices connect over Tailscale, they can pair a local LAN key so future sessions stream directly over Wi-Fi/Ethernet and keep working if the internet goes down.

- A saved LAN key permits: desktop sessions, interactive terminal shells, screen preview, hardware/load meters, and sending/syncing files.
- A saved LAN key does **not** permit: sleep/restart/shutdown, remote updates, browsing arbitrary folders, or creating new pairings (those require Tailscale).
- **Revoking LAN keys:** remove the pairing in the launcher's connection settings, revoke the device (`cl trust revoke <device>`), or delete `lan-host.json` / `lan-hosts.json` in your Computer Link data directory (see [docs/uninstall-and-support.md](uninstall-and-support.md)).

## What Setup Changes on Your Computer

Opening the launcher GUI on a fresh machine does **not** silently install binaries, modify PATH, start background services, or enable autostart, clipboard sync, phone power, or automatic updates. System changes happen only when you opt in (via `cl config`, the in-app **Setup** dialog, or toggling features in Settings):

| Area | What changes when you opt in |
| --- | --- |
| **Autostart** | Registers sign-in hosting (XDG Autostart on Linux, Startup apps on Windows, LaunchAgent on macOS) only when you enable **Host at sign-in** or run `cl config`. Fresh installs default `autostart: false`. |
| **Clipboard sync** | Defaults to **off** (`clipboard_sync: false`) on fresh installs. When enabled, syncs plain-text clipboard across your online hosting devices. |
| **Phone power service** | Defaults to **off** (`power_agent: false`) on fresh installs. `power-agent` listens for authenticated phone/remote power requests only when started via **Settings → Hosting**, **Phone panel**, or `cl config`. Stopping it in Settings keeps it off across restarts. |
| **Per-device approval** | Defaults to **off** (`require_device_approval: false`). Turn on in **Settings → Hosting** or with `cl trust require on` to require per-device approval in `trusted-devices.json`. |
| **Firewall** | After prompting, opens UDP 47820 (desktop & file transfers) and TCP 47820 (phone power panel) on Tailscale — and optionally LAN subnets on Linux `ufw` — for incoming connections. |
| **Input helper (Windows)** | After prompting, installs `computer-link-input.exe` in Program Files and a scheduled task that runs it as administrator during desktop sessions. Anyone allowed to control the desktop can then use windows with administrator rights too, and so could a program already running as you that takes over the host. |
| **Tailscale Shields Up** | After prompting, sets `tailscale set --shields-up=false` so your other devices can reach this host. |
| **CLI & PATH** | `cl config` installs `~/.local/bin/cl` (Unix) or `cl.cmd` + user `PATH` entry (Windows). Opening the GUI never modifies `PATH` or copies binaries. |
| **Integrations** | If installed, `cl config` registers the `cl mcp` server for Claude Code / Codex. |
| **Computer use by agents** | Defaults to **off**. `cl computer-use allow APP` (or `--all`) lets coding agents, on this computer and on your other computers while it hosts, see and operate that app through Freefall. The agent's model provider gets the screenshots. |
| **Foreground control** | Requires `cl computer-use allow APP --foreground` separately for each app. It moves the real pointer and sends real keystrokes without Freefall’s safety checks. The window crop may contain sensitive fields or overlays. Focus can change during input. Only grant access to agents you trust. |
| **Automatic updates** | Defaults to **off** (`auto_update: false`) on fresh installs. When enabled in **Settings → Diagnostics & app**, builds from a git clone check GitHub `main`, rebuild locally, and accept update requests from trusted computers. If it is off, check for updates locally in the launcher or run `cl update`. |

## Sensitive Data & Logs

- **MCP command arguments:** When using `cl mcp` with coding agents, tool invocations and arguments are written to `mcp-commands.jsonl` (owner-only permissions) in the data directory. Do not pass passwords, API tokens, or secrets directly in shell command arguments.
- **Session & launcher logs:** Normal launcher and host logs omit file contents and user session filenames, but check log excerpts before attaching them to a public GitHub issue.
