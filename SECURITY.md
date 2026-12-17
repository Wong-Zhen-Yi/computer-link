# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Computer Link, please report it privately using **GitHub Security Advisories** ("Report a vulnerability" on the repository's Security tab) rather than opening a public issue.

Please include:

- A description of the issue and potential impact
- Steps to reproduce or a proof of concept
- Affected OS / commit (`cl --version`)

## Supported Builds

Computer Link currently tracks rolling `main`. Security fixes are applied to `main`; source builds from a git checkout can update with `cl update`.

## Trust Model Overview

Computer Link is designed for **your own devices signed in to the same Tailscale user account**:

- **Same Tailscale user = full control by default.** Any untagged device signed in as the same Tailscale user can view/control the desktop, read/write/sync files anywhere the host user has access, trigger power actions (sleep, restart, shut down), and request updates.
- **Opt-in per-device approval.** Turn on **Require per-device approval** in **Settings → Hosting** (or run `cl trust require on`) to block unapproved Tailscale peers and saved LAN pairings until you explicitly approve them on the host (`cl trust approve <device>`).
- **Saved LAN keys** allow direct LAN desktop sessions and file transfers without Tailscale once two devices have paired over Tailscale. Power actions, remote updates, folder browsing, and pairing still require Tailscale. Revoking a trusted device also forgets its saved LAN pairing.
- **Fresh installs default background services and opt-ins to off:** `autostart`, `clipboard_sync`, `power_agent`, and `auto_update` are all `false`, and opening the GUI does not silently install binaries, modify `PATH`, or spawn background services.
- **MCP logs:** `cl mcp` records tool invocations and arguments in `mcp-commands.jsonl` (owner-only permissions) for debugging; avoid passing passwords or secrets as command arguments.

For the full threat model, system changes made by setup, and key revocation steps, see [docs/security.md](docs/security.md).
