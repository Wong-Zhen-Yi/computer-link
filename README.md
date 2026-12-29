# Computer Link

Fast, private remote desktop, file transfer, and power control between **your own computers** — over Tailscale first, with direct LAN streaming and offline-internet resilience once paired.

One Rust binary (`computer-link`, installed as `cl`) acts as both host and viewer on Linux, Windows, and macOS. Computer Link is a personal project with a private repository.

![Computer Link launcher with example devices and file transfers](docs/images/launcher-demo.webp)

*Launcher demo with simulated devices.*

## Contents

- [Why Computer Link?](#why-computer-link)
- [Platform Feature Matrix](#platform-feature-matrix)
- [Before You Start (Requirements)](#before-you-start-requirements)
- [Install & Build](#install--build)
- [First Connection](#first-connection)
- [FAQ & Troubleshooting](#faq--troubleshooting)
- [Documentation](#documentation)
- [License](#license)

---

## Travel and recovery

Open **Settings → Diagnostics & app → Update health, streaming and recovery**. Run these checks before leaving home.

1. On both computers, run `cl health`. Check the running and installed builds against GitHub. Use `cl update` locally or `cl health --retry DEVICE` on an online peer that allows remote updates. Older peers only report the running build.
2. Leave the host plugged in, awake, signed in and hosting. On the travel computer, switch to a phone hotspot, sign in to the same Tailscale account and run `cl diagnose DEVICE`. The live probe uses the Tailscale address. The latency and loss summary uses up to 30 saved samples across sessions and routes.
3. Test `cl connect DEVICE --via tailscale --profile work` from the hotspot. Select Auto or Tailscale instead of LAN-only when travelling. A relay can add latency. A successful probe alone does not test sustained video bandwidth.
4. Run `cl benchmark` while idle for a three-second 1080p60 synthetic H.264 test. It measures local codec delay without capturing the desktop or testing network speed.

Search completed operations with `cl history [TEXT]`. The latest 1,000 entries stay on this computer. They include UTC completion time, duration, operation, peer or build, and outcome. File names and contents are omitted. Set `COMPUTER_LINK_NO_HISTORY=1` before starting a process to skip recording its operations.

### Verify and restore

- `cl backup compare DEVICE LOCAL REMOTE` checks existing folders by SHA-256 without copying. `cl sync DEVICE LOCAL REMOTE --verify` pushes changes and checks the result.
- `cl backup snapshot SOURCE SNAPSHOT` creates an independent local copy and a SHA-256 manifest. Choose a **new** folder outside the source, preferably on a separate drive. Use a quiet folder and allow room for a full copy.
- `cl backup verify SNAPSHOT` detects missing, extra or changed entries. `cl backup restore SNAPSHOT NEW_FOLDER` verifies first and rechecks the new copy. Review it before replacing any originals.
- Snapshots preserve regular file contents and directories, including empty ones. Links and special files are rejected. Permissions, timestamps and extended metadata are outside the snapshot. A failed operation can leave a partial folder. Scheduled mirrors do not keep earlier versions automatically.

## Why Computer Link?

Computer Link is built specifically for **personal multi-machine setups** (all devices signed in to the same Tailscale user account) — not third-party IT support or public relay servers:

- **Direct LAN after pairing:** devices authenticate over Tailscale, then stream directly over your local Wi-Fi/Ethernet. Once paired, LAN sessions keep working even if your internet goes down.
- **Low-latency Work & Game streaming:** GStreamer H.264 + Opus over a single QUIC connection (UDP 47820), preferring NVENC / platform hardware encoders. On Linux X11, shared-memory capture reads the screen without grabbing the X server so games keep their frame rate. Windows hosts request finer timer resolution during desktop sessions to reduce bursts of closely spaced frames.
- **Built-in file transfer & 1-to-1 folder sync:** two-pane browser, drag-and-drop, resumable transfers, and scheduled folder backups without opening a desktop session.
- **Interactive terminal:** click **Terminal** to open a local or remote shell and start typing immediately.
- **No-app phone power panel:** sleep, wake (Wake-on-LAN), restart, or shut down your computers from a phone browser over Tailscale. Open **Activity** to check drive usage, processes, and fan speeds. Tap a running job to see its details. **Files** keeps uploads pointed at the original computer even if you switch computers mid-transfer. In a browser desktop, tap **View only** to reopen session options and restore input.
- **Coding-agent MCP (`cl mcp`):** built-in Model Context Protocol server for Claude Code, Codex, and T3 Code with fast LAN sync, `run_command` (`cwd` + PowerShell `-EncodedCommand`), `wake_device`, and opt-in computer use (`cl computer-use`: agents see and operate an app you allow, here or on another of your computers, through [Freefall](https://github.com/walidboulanouar/freefall) or [optional foreground tools](docs/reference.md#foreground-control)). Multi-machine compute pool and render offload live in the standalone **Render Link** app.

---

## Platform Feature Matrix

| Feature | Linux (X11) | Linux (Wayland) | Windows | macOS (Apple Silicon & Intel) |
| --- | :---: | :---: | :---: | :---: |
| **Viewer (connect to other hosts)** | Yes | Yes | Yes | Yes |
| **Desktop hosting (60 fps Work / Game)** | Yes | **No** (X11 required) | Yes | Yes (screen recording permission required) |
| **Background hosting at sign-in** | Yes (XDG Autostart) | **No** (X11 required) | Yes (Startup apps + tray) | Yes (LaunchAgent) |
| **System tray controls** | No | No | Yes | No |
| **Desktop audio capture (as host)** | Yes | — | Yes | ScreenCaptureKit on macOS 13+ (experimental) |
| **[Microphone input on the host](#share-your-microphone)** | PipeWire | Viewer only | USB/IP client | Core Audio plug-in |
| **File transfer & folder sync** | Yes | Yes (as client) | Yes | Yes |
| **Remote power target (sleep/restart/shutdown)** | Yes (systemd) | Yes (systemd, with phone power enabled) | Yes | Yes (macOS permissions apply) |
| **Game controllers (as host)** | Yes (`uinput`) | — | USB/IP (experimental) or ViGEmBus | No |
| **Choose Monitor layout apply** | Yes | — | Yes | Read-only |
| **Virtual displays** | No | No | No | No |

> [!IMPORTANT]
> **Linux Wayland users:** Hosting requires an **X11 desktop session**. Ubuntu 24.04+, Fedora, and modern GNOME/KDE default to Wayland. You can still use Computer Link on Wayland to **view** other computers; to **host** from Linux, sign out and choose **Ubuntu on Xorg** / **GNOME on Xorg** / **Plasma (X11)** from the gear/session menu on the login screen.

---

## Before You Start (Requirements)

1. **Tailscale account:** Install and sign in to [Tailscale](https://tailscale.com) with the **same personal account** on every computer you want to connect.
2. **Rust toolchain:** Install the current stable Rust toolchain from [rustup.rs](https://rustup.rs). The locked dependencies require Rust 1.96 or later.
3. **GStreamer runtime & dev packages:**
   - **Linux (Debian/Ubuntu):** `sudo apt-get install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav pkg-config` (other distros: install the equivalent GStreamer 1.0 dev + base/good/bad/ugly/libav packages).
   - **macOS:** Homebrew (`brew install gstreamer pkg-config`) — handled automatically by `Setup Computer Link.command`.
   - **Windows:** GStreamer 1.24+ MSVC runtime & development installers + Visual Studio C++ Build Tools — handled automatically by `Setup Computer Link.cmd` via `winget`.
4. **Network:** UDP `47820` (desktop & file transfers) and TCP `47820` (phone power panel) allowed over Tailscale (`cl config` offers to configure `ufw` on Linux and Windows Firewall).

---

## Install & Build

If you have access to the private repository, build Computer Link from source:

```bash
git clone https://github.com/Wong-Zhen-Yi/computer-link.git
cd computer-link
```

### Linux (X11)
```bash
cargo build --release
./target/release/computer-link config
```
Open a new terminal and run `cl` (or `~/.local/bin/cl`).

### Windows
Double-click [`Setup Computer Link.cmd`](Setup%20Computer%20Link.cmd). It installs missing prerequisites via `winget`, builds `computer-link.exe` (first build can take ~20–30 minutes), adds `cl` to your user `Path`, and runs `cl config`. Then open a new terminal and run `cl`.

### macOS
Double-click [`Setup Computer Link.command`](Setup%20Computer%20Link.command) (or right-click → **Open** on first run if Gatekeeper prompts). It installs Homebrew dependencies if needed, builds the binary, and runs `cl config`. Then open a new Terminal and run `cl`.

---

## First Connection

1. **Sign in to Tailscale** on both computers using the same account (if you aren't signed in, the launcher shows a **Sign in** button at the top right).
2. **Run setup (`cl config` or Settings → Setup and diagnostics)** on the computer you want to host so firewall rules and Tailscale Shields Up (`--shields-up=false`) are configured.
3. Click **Start hosting** in the **This computer** panel on the host machine.
4. On your other computer, select the host in the sidebar and click **Connect** (or open **Files** / **Transfers**).

> [!NOTE]
> Fresh installs default **Host at sign-in** and **Clipboard sync** to **off**, and opening the launcher GUI does not silently install files or start background services until you opt in via setup or Settings.

---

## Desktop sound and game controllers

On macOS 13 or later, grant **Screen & System Audio Recording** permission to share desktop sound through ScreenCaptureKit. This path excludes Computer Link’s own audio. Older Macs can use a loopback device. To override automatic capture, set `COMPUTER_LINK_MACOS_AUDIO_DEVICE` to a Core Audio device ID or UID.

On Windows, the [signed USB/IP client](drivers/microphone/README.md#windows) also enables experimental controller forwarding in Game mode. Computer Link supplies the wired controller and rumble reports. If you already use ViGEmBus, set `COMPUTER_LINK_GAMEPAD=vigem` before starting the host to prefer it. Without USB/IP, existing ViGEmBus installs are used automatically. To build without the legacy driver library, run `cargo build --release --no-default-features`.

## Bundle GStreamer plugins

Run `cl bundle-plugins <new-directory>` on the target platform after installing GStreamer. The directory contains a copy of this executable, plugins for the detected pipelines, a `plugins.tsv` inventory with licenses and SHA-256 hashes, and a launcher. Use the included `cl` or `cl.cmd` to limit plugin discovery to that set. Run it with `benchmark` to check the video path. Rebuild the bundle after changing GPU families or GStreamer versions.

This stages plugin files only. The matching GStreamer runtime, shared libraries and GPU drivers must still be installed. Review the inventory and the licenses of linked libraries before redistribution.

## Share your microphone

In a desktop session, click **Share mic** on the selected computer in the launcher or press **Ctrl+Alt+I** in the viewer. You can also start with `cl connect <device> --mic`. Grant microphone permission on the viewer if prompted. **MIC ON** means the viewer is sending its default input, even when you switch windows.

In the app on the host, select the input for your platform.

| Host | Setup and input |
| --- | --- |
| Linux X11 | Run PipeWire 0.3.50 or newer. Computer Link creates the input directly. Select **Computer Link Microphone** while sharing. |
| Windows | [Install the signed usbip-win2 client once](drivers/microphone/README.md#windows). Start sharing, then select **Computer Link Microphone**. |
| macOS | On the host, [install the experimental Core Audio plug-in](drivers/microphone/README.md#macos), restart, then select **Computer Link Microphone**. |

On Windows, Computer Link emulates a USB microphone locally. You don't need to build or sign a driver. Without usbip-win2, an existing **Line 1 (Virtual Audio Cable)** or **CABLE Output** also works. On macOS, **VB-Cable** remains a fallback.

Keep the host's sound output separate from the virtual cable. **Mute** only silences desktop playback. Use **Stop mic** or **Ctrl+Alt+I** to stop sharing. Sharing starts off, resets on disconnect or reconnect, and is unavailable in view-only and phone sessions.

## Transfers and monitors

- In the default **Transfers** view, drop files or folders anywhere in the launcher, use **Files** or **Folder**, or paste copied items. Review names and sizes, remove individual items, pick a destination folder on the host with **Choose folder…** (or reset with **Default**), then click **Send** beside the selected computer. In the folder picker, click the current folder to type a path, then use **Go** to check it before saving. Failed sends can be retried after fixing the destination, and **Browse and sync files** opens the two-pane browser. The optional **Detailed** layout keeps its quick-send behavior.
- In **Choose Monitor**, click a numbered screen or its name to choose what the next connection captures. A checkmark marks the selection. **Primary** identifies the host’s main display. On supported Windows and Linux X11 hosts, drag screens to rearrange them or click a resolution to edit the display mode. Use **Keep changes** or **Undo** before the countdown ends. macOS hosts support capture selection with a read-only layout.

## CLI and MCP controls

If a computer stops responding, run `cl recover diagnose office` or use
`recover_device` to check its SSH routes and load. [Recovery options](docs/reference.md#reach-a-computer-that-stopped-answering)
include background checks and a timed pause for Computer Link's own update build.

When you give `cl launch` or the `launch_app` MCP tool a computer name, it checks only matching computers for hosting. An IP address still triggers a full device survey. If the name is unknown, the error lists available computers.

Use `cl activity` for local hardware readings or `cl activity --device office` for another computer. The launcher and phone panel show the same host measurements. Swap includes Windows page files. On macOS the startup disk includes its shared Data volume. GPU memory can be shared with the system, so some adapters report only bytes in use. Missing sensors stay unavailable, and estimated power is labeled.

Run `cl --help` for the command list. Each public command has an MCP tool named `cl_<command>`, with hyphens changed to underscores. For example, call `cl_activity` with `{"args":["--device","office"]}` for the same reading as `cl activity --device office`. Pass each argument separately, including paths with spaces. Use `{"args":["--help"]}` or `{"args":["start","--help"]}` for options. The original typed tools such as `start_session`, `send_files` and `run_command` remain available.

| Task | CLI examples |
| --- | --- |
| View or control a desktop | `cl connect office --profile game --fps 120 --fullscreen`, `cl preview office screen.jpg --monitor 0` |
| Check the host and end a session | `cl hosting status`, `cl hosting start office`, `cl hosting disconnect office`, `cl hosting autostart true` |
| Inspect hardware and processes | `cl activity`, `cl activity --device office`, `cl stop-process PID NAME --device office` |
| Adjust fans | `cl fan 65 --id FAN_ID --device office`, `cl fan auto --all --device office` |
| Browse and transfer files | `cl files`, `cl files --device office`, `cl transfers`, `cl send --help`, `cl get --help`, `cl sync --help` |
| Copy text | `cl clipboard get`, `printf hello \| cl clipboard set`, `printf hello \| cl clipboard send office`. The receiving host must enable clipboard sync. |
| Schedule backups | `cl schedule add office ./work --every day`, `cl schedule list`, `cl schedule run 1`, `cl schedule every 1 week`, `cl schedule remove 1` |
| Open a shell or app | `cl terminal --local`, `cl terminal office --ssh-fallback`, `cl launch office PROGRAM` |
| Configure networking | `cl routes office lan`, `cl tailscale status`, `cl tailscale shields-up true`, `cl sharing`, `cl sharing PORT true` |
| Manage services and preferences | `cl phone start`, `cl phone status`, `cl settings --clipboard-sync true`, `cl settings --auto-update true` |
| Inspect coding agents | `cl agents`, `cl agents codex status`, `cl mcp log`, `cl computer-use session APP` |

Use `cl preview office screen.jpg --watch` to refresh the same file as the desktop changes. MCP clients can call `preview_screen` with `{"device":"office"}` for an inline JPEG.

Schedules run automatically while the launcher is open. Close it before editing schedules or running one manually so the two writers cannot overwrite one another. Internet sharing uses NetworkManager on Linux and ICS on Windows. macOS has read-only display layouts. Use `cl layout office` to get stable display paths, then pass a JSON command as one argument. For example, `cl layout office '{"Preset":{"name":"Desk"}}'` selects a preset. Use `cl monitors keep office` or `cl monitors revert office` during the host's countdown.

For interactive MCP calls, start `cl_terminal` or `cl_connect` with `{"args":["office"],"background":true}`. Use the returned ID with `cl_job`. For example, `{"id":1,"stdin":"toggle-stats\n"}` toggles the viewer HUD, `{"id":1}` drains output and `{"id":1,"stop":true}` stops the local job. For clipboard writes, pass the actual text in `stdin`. For example, use `cl_clipboard` with `{"args":["send","office"],"stdin":"hello"}`.

Only connect trusted MCP clients. These tools can open a local shell, read the clipboard, access files, change settings and control power. Computer-use grants are managed locally with `cl computer-use allow`. For real pointer and keyboard input, grant `cl computer-use allow APP --foreground` separately and add `--foreground` to the session. On Linux X11 this tries linux-computer-use first and falls back to mcp-pyautogui at startup. The CLI session prints JSON and reads one array of step strings per line until completion or EOF. MCP clients use `computer_use_start`, `computer_use_step` and `computer_use_stop` for this interaction.

## Compute pool & render offload

Multi-machine render offload, compute pool scheduling (`pool`, `map`, `pipeline`, `pool_*` MCP tools), the load guard, the Renders monitor, and `scripts/render-offload/` have moved into the standalone **Render Link** repository (`render-link`), which uses Computer Link (`cl run`, `cl send`, `cl get`, `cl sync`, `cl devices`) as its LAN/Tailscale transport.

## FAQ & Troubleshooting

- **Why is "Start hosting" disabled on Linux?**
  You are likely in a Wayland session (`echo $XDG_SESSION_TYPE`). Sign out and pick an **X11 / Xorg** session at the login screen. Viewing other computers still works from Wayland.
- **Tailscale says "You're not signed in to Tailscale" or "Incoming blocked":**
  Click the **Sign in** button or the Tailscale pill in the top bar to sign in and turn off Shields Up (`tailscale set --shields-up=false`).
- **One computer updated and the other won't connect:**
  Source builds track rolling `main`, and protocol changes require both computers to be on compatible builds. Update both machines together using `cl update` (or `cl update --force` to rebuild cleanly). The launcher waits for its active sessions to close before restarting, and the managed host waits for active connections to finish.
- **How do I compare installed builds?**
  Run `cl --version` on each computer. Compare the commit in the final parentheses, for example `0.1.0 2026-12-17 (4f5098a)`. The date is optional.
- **How do I use Alt+Tab on the other computer?**
  Make the session fullscreen (**Ctrl+Alt+F**). Alt+Tab, the Windows key and (on a Mac) Cmd+Tab then go to the other computer, and in a window they keep switching your own windows. Press **Ctrl+Alt+K** or click **Send Alt+Tab** next to **Exit fullscreen** to switch for the session, or pick **Window and fullscreen** under Settings → **Send Alt+Tab in**. A Mac viewer needs Accessibility permission for this. See [docs/reference.md](docs/reference.md#alttab-and-system-shortcuts).
- **Why do my clicks do nothing on a Windows computer?**
  Windows ignores remote clicks and keys on windows with administrator rights, such as Task Manager, and on Windows Security prompts. Run `cl config` on the Windows computer and accept the **Administrator windows** item. See [docs/reference.md](docs/reference.md#clicks-that-do-nothing-on-a-windows-host).
- **Where are the logs, and how do I completely uninstall?**
  See [docs/uninstall-and-support.md](docs/uninstall-and-support.md) for the consolidated log-locations table and per-OS full-removal checklist.
- **How does security work?**
  See [docs/security.md](docs/security.md) and [SECURITY.md](SECURITY.md) for the same-user threat model, LAN key scope, and what setup changes.

---

## Documentation

- [docs/reference.md](docs/reference.md) — Complete CLI, setup, LAN sessions, file transfer, coding agents (`cl mcp`), and build/test manual
- [docs/security.md](docs/security.md) & [SECURITY.md](SECURITY.md) — Threat model, setup changes, and vulnerability reporting
- [docs/uninstall-and-support.md](docs/uninstall-and-support.md) — Full per-OS uninstall checklist, log locations, and issue reporting
- [docs/design.md](docs/design.md) — Protocol and architecture design
- [docs/always-on-hosting.md](docs/always-on-hosting.md) — Background host supervision details

---

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) and [MIT](LICENSE-MIT).
