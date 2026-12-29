# Uninstall, Log Locations & Support

## Complete Removal Checklist

Running `cl uninstall` (or clicking **Uninstall…** in **Setup and diagnostics…**) stops hosting and the phone power service, removes startup entries, and unregisters the Claude Code and Codex MCP servers. It keeps your preferences, LAN keys, and received files. On Linux and macOS it also removes the installed copy and the managed `cl` link. Close the launcher before removing remaining files.

If you used the old Chrome extension, remove Computer Link from `chrome://extensions`. Setup and uninstall clean up the old native messaging registration. For a custom Chrome data directory on Linux or macOS, set `CHROME_USER_DATA_DIR` to its absolute path when running `cl config`.

To remove **everything** from your computer, follow the checklist for your OS:

### Linux
1. Run `cl uninstall` (stops the background host and removes `~/.local/share/computer-link/bin/`, `~/.local/bin/cl`, XDG autostart entries, and MCP entries).
2. Remove saved preferences, LAN keys, and logs:
   ```bash
   rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/computer-link"
   rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/computer-link"
   ```
3. Revert optional system changes made during `cl config`:
   - **Firewall (`ufw`):** check `sudo ufw status numbered` and delete any `47820/udp` and `47820/tcp` rules added for Computer Link.
   - **Tailscale Shields Up:** if you previously had Shields Up enabled, re-enable it with `sudo tailscale set --shields-up=true`.
   - **Gamepads (`uinput`):** remove `/etc/udev/rules.d/60-computer-link-uinput.rules` if created.
   - **Shell profile:** remove the `# Added by Computer Link` `PATH` block from `~/.profile` / `~/.bashrc` / `~/.zshrc` if present.

### Windows
1. Run `.\computer-link.exe uninstall` (removes Startup apps registration, MCP entries, and offers to remove the Windows Firewall rule and the input helper).
2. Remove the `computer-link.exe` and `cl.cmd` files you installed. If you built from source, remove the clone once you have saved any local work.
3. Remove saved preferences, LAN keys, and logs:
   - Delete `%APPDATA%\computer-link`.
4. Revert optional system changes:
   - **User `PATH`:** remove the Computer Link directory from System Properties → Environment Variables → User `Path`.
   - **Tailscale Shields Up:** re-enable in the Tailscale tray menu or `tailscale set --shields-up=true` if desired.
   - **Input helper:** verify that `C:\Program Files\Computer Link` and the scheduled task `Computer Link Input` are gone.
   - **Windows Firewall:** verify that the `Computer Link` and `Computer Link phone app` rules are gone. They use UDP and TCP respectively, on the configured host port.

### macOS
1. Run `cl uninstall` (removes `~/.local/bin/cl`, `LaunchAgent` plists under `~/Library/LaunchAgents/`, and MCP entries).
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
| `power-agent.log` | Background phone power and remote-hosting helper (Linux and macOS) | Appends (rotates on Linux) |
| `mcp-commands.jsonl` | `cl mcp` tool calls and errors, including arguments | Rotates to `mcp-commands.1.jsonl` |
| `host.json` / `app.ron` | Host & launcher preferences (not a log, useful for debugging config) | — |

---

## Getting Help & Filing an Issue

If you have access to the private repository, file a [Computer Link issue](https://github.com/Wong-Zhen-Yi/computer-link/issues) and include:

1. Output of `cl --version` on both computers.
2. Output of `cl config --check` on the affected computer.
3. OS and desktop session type (on Linux, whether you are on **X11** or **Wayland** via `echo $XDG_SESSION_TYPE`).
4. Relevant lines from the log files above (redact any hostnames, IPs, or tokens you don't want public).
