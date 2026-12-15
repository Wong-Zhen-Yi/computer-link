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

### 2. Saved LAN Keys (Direct Local Network)
When two of your devices connect over Tailscale, they can pair a local LAN key so future sessions stream directly over Wi-Fi/Ethernet and keep working if the internet goes down.

- A saved LAN key permits: desktop sessions, interactive terminal shells, screen preview, hardware/load meters, and sending/syncing files.
- A saved LAN key does **not** permit: sleep/restart/shutdown, remote updates, browsing arbitrary folders, or creating new pairings (those require Tailscale).
- **Revoking LAN keys:** remove the pairing in the launcher's connection settings or delete `lan-peers.json` / `lan-key.json` in your Computer Link data directory (see [docs/uninstall-and-support.md](uninstall-and-support.md)).

## What Setup Changes on Your Computer

Opening the launcher GUI on a fresh machine does **not** silently install binaries, modify PATH, start background services, or enable autostart/clipboard sync. System changes happen only when you opt in (via `cl config`, the in-app **Setup** dialog, or toggling features in Settings):

| Area | What changes when you opt in |
| --- | --- |
| **Autostart** | Registers sign-in hosting (XDG Autostart on Linux, Startup apps on Windows, LaunchAgent on macOS) only when you enable **Host at sign-in** or run `cl config`. Fresh installs default `autostart: false`. |
| **Clipboard sync** | Defaults to **off** (`clipboard_sync: false`) on fresh installs. When enabled, syncs plain-text clipboard across your online hosting devices. |
| **Phone power service** | `power-agent` listens for authenticated phone/remote power requests. You can start or stop it from **Settings → Hosting**. |
| **Firewall** | After prompting, opens UDP 47820 (desktop & file transfers) and TCP 47820 (phone power panel) on Tailscale — and optionally LAN subnets on Linux `ufw` — for incoming connections. |
| **Tailscale Shields Up** | After prompting, sets `tailscale set --shields-up=false` so your other devices can reach this host. |
| **CLI & PATH** | `cl config` installs `~/.local/bin/cl` (Unix) or `cl.cmd` + user `PATH` entry (Windows). |
| **Integrations** | If installed, `cl config` registers the Chrome extension native messaging host and the `cl mcp` server for Claude Code / Codex. |
| **Automatic updates** | Builds from a git clone check GitHub `main` and rebuild locally. Active desktop/terminal sessions are not interrupted automatically — the launcher waits until sessions close or you click **Restart to update**. |

## Sensitive Data & Logs

- **MCP command arguments:** When using `cl mcp` with coding agents, tool invocations and arguments may be written to `mcp.log`. Do not pass passwords, API tokens, or secrets directly in shell command arguments.
- **Session & launcher logs:** Normal launcher and host logs omit file contents and user session filenames, but check log excerpts before attaching them to a public GitHub issue.
