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

- **Same Tailscale user = full control.** Any untagged device signed in as the same Tailscale user can view/control the desktop, read/write/sync files anywhere the host user has access, trigger power actions (sleep, restart, shut down), and request updates.
- **Saved LAN keys** allow direct LAN desktop sessions and file transfers without Tailscale once two devices have paired over Tailscale. Power actions, remote updates, folder browsing, and pairing still require Tailscale.
- **Fresh installs default `autostart` and `clipboard_sync` to off** so nothing persists or syncs in the background until you opt in.
- **MCP logs:** `cl mcp` records tool invocations for debugging; avoid passing passwords or secrets as command arguments.

For the full threat model, system changes made by setup, and key revocation steps, see [docs/security.md](docs/security.md).
