# Uninstall, Log Locations & Support

## Complete Removal Checklist

Running `cl uninstall` (or clicking **Uninstall…** in **Setup and diagnostics…**) removes the installed host binary, startup entries, Chrome native host, and Claude Code / Codex MCP registrations, while keeping your preferences (`host.json`, `app.ron`, LAN keys) in case you reinstall.

To remove **everything** from your computer, follow the checklist for your OS:

### Linux
1. Run `cl uninstall` (stops the background host and removes `~/.local/share/computer-link/bin/`, `~/.local/bin/cl`, XDG autostart entries, Chrome companion, and MCP entries).
2. Stop any running phone power service if still active: `pkill -f "computer-link power-agent"` (or stop it from **Settings** first).
3. Remove saved preferences, LAN keys, and logs:
   ```bash
   rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/computer-link"
   rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/computer-link"
   ```
4. Revert optional system changes made during `cl config`:
   - **Firewall (`ufw`):** check `sudo ufw status numbered` and delete any `47820/udp` and `47820/tcp` rules added for Computer Link.
   - **Tailscale Shields Up:** if you previously had Shields Up enabled, re-enable it with `sudo tailscale set --shields-up=true`.
   - **Gamepads (`uinput`):** remove `/etc/udev/rules.d/99-computer-link-uinput.rules` if created.
   - **Shell profile:** remove the `# Added by Computer Link` `PATH` block from `~/.profile` / `~/.bashrc` / `~/.zshrc` if present.

### Windows
1. Run `.\computer-link.exe uninstall` (removes Startup apps registration, Chrome companion, MCP entries, and offers to remove the Windows Firewall rule).
2. Remove the folder where you placed `computer-link.exe` (and `cl.cmd`), plus the source clone (`%USERPROFILE%\computer-link`) if built from source.
3. Remove saved preferences, LAN keys, and logs:
   - Delete `%APPDATA%\computer-link`
   - Delete `%LOCALAPPDATA%\computer-link` (if present)
4. Revert optional system changes:
   - **User `PATH`:** remove the Computer Link directory from System Properties → Environment Variables → User `Path`.
   - **Tailscale Shields Up:** re-enable in the Tailscale tray menu or `tailscale set --shields-up=true` if desired.
   - **Windows Firewall:** verify no inbound rules remain for `Computer Link` (UDP/TCP 47820).

### macOS
1. Run `cl uninstall` (removes `~/.local/bin/cl`, `LaunchAgent` plists under `~/Library/LaunchAgents/`, Chrome companion, and MCP entries).
2. Remove saved preferences, LAN keys, and logs:
   ```bash
   rm -rf "$HOME/Library/Application Support/computer-link"
   ```
3. Revert optional system changes:
   - **Shell profile:** remove the `# Added by Computer Link` `PATH` line from `~/.zprofile` or `~/.bash_profile`.
   - **Privacy permissions:** optionally remove Computer Link from **System Settings → Privacy & Security → Screen Recording** and **Accessibility**.
   - **Tailscale Shields Up:** re-enable in the Tailscale menu bar app if desired.

---

## Log Locations

All Computer Link logs live inside the per-user data directory:

- **Linux:** `${XDG_DATA_HOME:-$HOME/.local/share}/computer-link/`
- **Windows:** `%APPDATA%\computer-link\data\`
- **macOS:** `~/Library/Application Support/computer-link/`

| File | What it records | Rotation |
| --- | --- | --- |
| `launcher.log` | Launcher GUI startup, updates, and fatal launch errors | Appends; rotates to `launcher.log.1` at 1 MiB |
| `host.log` | Background host lifecycle, incoming connections, capture/encode errors | Appends; rotates to `host.log.1` |
| `power-agent.log` | Background phone power & remote-hosting helper | Appends |
| `mcp.log` | `cl mcp` coding agent tool calls and errors (redact secrets before sharing) | Appends |
| `session-*.log` | Verbose client/host logs when **Debug logs for new sessions** is checked | Per session |
| `host.json` / `app.ron` | Host & launcher preferences (not a log, useful for debugging config) | — |

---

## Getting Help & Filing an Issue

If something isn't working, open an issue at [github.com/Wong-Zhen-Yi/computer-link/issues](https://github.com/Wong-Zhen-Yi/computer-link/issues) and include:

1. Output of `cl --version` on both computers.
2. Output of `cl config --check` on the affected computer.
3. OS and desktop session type (on Linux, whether you are on **X11** or **Wayland** via `echo $XDG_SESSION_TYPE`).
4. Relevant lines from the log files above (redact any hostnames, IPs, or tokens you don't want public).
