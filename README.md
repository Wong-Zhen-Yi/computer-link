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
- **Coding-agent MCP, compute pool & load guard (`cl mcp`, `cl pool`):** built-in Model Context Protocol server for Claude Code, Codex, and T3 Code with fast LAN sync, `run_command` (`cwd` + PowerShell `-EncodedCommand`), `wake_device`, opt-in computer use (`cl computer-use`: agents see and operate an app you allow, here or on another of your computers, through [Freefall](https://github.com/walidboulanouar/freefall)), lock-/RAM-/VRAM-reservation-aware `pool_run`/`pool_submit`/`pool_map`/`pool_pipeline`, per-job memory limits (`systemd-run` `MemoryMax` on Linux, Job Object limits on Windows), a lightweight background load guard inside `host --managed` that holds new jobs and pauses/resumes pool-started jobs under memory pressure, and event-driven `pool_watch` alerts.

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

## Compute pool jobs

`cl pool` runs one heavy command (a render, bake, Unreal build, encode, test run or sweep) on the best of your computers, behind the shared locks and memory guard, and brings the results back. Coding agents use the same thing through the `pool_*` MCP tools.

**Before packing up a laptop**, switch off **This computer → Compute pool** beside **Start hosting**. Leave the laptop open while it says **Finishing pool work**. When it says **Out of pool. Safe to pack up.**, the current jobs have finished writing their results. Wait for any separate transfers you need. You can collect saved results later with `cl pool wait` when the computer is reachable.

Switching off immediately blocks new jobs and rejects waiting jobs here, including explicit targets. Running jobs keep their normal time limits. Hosting, transfers, remote access and manual Blender sessions stay independent. The setting works offline and survives restarts. Switch it on again to accept new work. Existing installations default to on. If you see **Update pool worker**, update it when idle before relying on the switch. See [worker upgrades](scripts/render-offload/README.md#participation-and-upgrades).

```sh
cl pool participation off                        # finish current work, refuse new work here
cl pool participation                            # local state, including finishing and worker_update_required
cl pool participation on                         # accept new work again
cl pool status                                   # machines, memory, GPU, running and waiting jobs
cl pool submit --target room-pc --job my-scene --owner "my thread" \
  --sync-in ./scene --out ./renders --timeout 3600 -- \
  blender -b {in}/scene.blend -o {out}/f_#### -f 1
cl pool wait <run_id> --json                     # ends when the job does; prints result paths
cl pool jobs                                     # every job, with its owner and failure reason
cl pool cancel <run_id>
```

- **Results belong to one run.** Each run writes to its own output folder, so two jobs with the same `--job` name never mix files. The job's `{in}` folder stays between runs, which keeps syncs and builds incremental. A second run that arrives while the first is still uploading, queued or running sends its inputs to a private folder; the worker moves them into `{in}` when its turn comes.
- **`submit` remembers `--out`.** `cl pool wait <run_id>` collects into that folder, also when the job failed, and prints absolute paths plus a Markdown image tag for each picture.
- **To be told when a job ends,** run `cl pool wait <run_id> --json` as a background command. It exits with the job's exit code. In T3 Code and Claude Code the end of a background command wakes the agent.
- **Time limits.** `--timeout SECONDS` ends the command's whole process tree (exit code 124, status `timed_out`). `--wait SECONDS` is how long a job may queue for a busy lock or for memory: 300 for `run`, 86400 for `submit`.
- **Changed inputs.** `--sync-in` compares size and modified time; add `--checksum` to compare SHA-256 as well. A file that is sent gets the current time on the worker, so a build there (Unreal, Cargo, Make) sees it as newer than its last output even when you edited it long ago or in another checkout.
- **Heavy work never lands on a small PC by accident.** With `--target auto`, render, bake and Unreal jobs (`--kind render|bake|unreal`, Blender commands, `.blend` and `.uproject` arguments) wait for a remote worker or fail with a clear message when the local computer has 18 GB of memory or less. `--target local` runs them here when participation is on.
- **Single Blender jobs only (no multi-machine pooling).** Single Blender jobs can still be delegated with `cl pool run`, `cl pool submit`, or `render-offload blender`. Multi-machine fan-out and splitting (`cl pool map`, `pool_map`, pipeline `map` stages, `render-offload blender --split`, `render-offload map`/`batch`) reject Blender jobs.
- **Two heavy jobs at once.** On Windows and Linux hosts, whatever their memory, a build can run alongside a render, and a second render alongside the first, when what they reserve fits the free RAM and VRAM (`--reserve-ram-mib`, `--reserve-vram-mib`). A third heavy job waits. `--whole-gpu` still runs alone on the card, and a card whose memory cannot be measured runs one GPU job at a time. `--lock auto` uses the GPU lane for jobs that reserve VRAM or request the whole GPU. Use `--lock cpu` for a CPU import with a small VRAM reservation. It still waits for an exclusive capture. Macs and hosts with an explicit `ASSET_GALLERY_LOCK` keep one shared lock. Higher `--priority` values go first within a local lane, then earlier arrivals.
- **Unreal and the GPU.** Pass `--whole-gpu` when a job needs the card to itself. Queued renders do not claim GPU memory or block the job ahead of them. A CPU job that needs no VRAM can still use the separate CPU lane.
- **Failures say why.** `wait`, `jobs` and `pool_run` return the worker's reason (`error`): a missing program, a timeout, not enough memory. "unknown run_id" means the run really doesn't exist; an unreachable worker is reported as such.
- **Cancel by run id.** A job name works only when one live run has it. With several, nothing is cancelled and they are listed with their owners (exit code 2).

- **Desktop GUI Renders tab.** Open **Renders** in the launcher's Screen card to see every computer in the compute pool together: live load-guard RAM/VRAM status, running/queued/recent pool jobs with on-demand logs and cancel, detected host render/encode/build processes, and a lightweight grid of rendered images, 3D objects, and videos (small lazy thumbnails capped in memory and released when leaving the tab).

- **Mac workers.** Pool jobs on a Mac run at background priority. Locked jobs run one at a time and wait for their RAM reservation plus 3 GiB for interactive use. Direct Blender commands default to half the CPU threads and the Python worker selects Metal when available. Choose a specific worker for jobs that depend on a particular operating system, installed program or GPU backend. Automatic scheduling also checks for common programs such as Blender on Python workers. It cannot infer every script’s dependencies or cap GPU utilization.

The worker that runs jobs on Windows, Linux and macOS, `render-worker.py`, and the `render-offload` command live in [`scripts/render-offload/`](scripts/render-offload/README.md).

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

- [docs/reference.md](docs/reference.md) — Complete CLI, setup, LAN sessions, file transfer, coding agents (`cl mcp`), Chrome extension, and build/test manual
- [docs/security.md](docs/security.md) & [SECURITY.md](SECURITY.md) — Threat model, setup changes, and vulnerability reporting
- [docs/uninstall-and-support.md](docs/uninstall-and-support.md) — Full per-OS uninstall checklist, log locations, and issue reporting
- [docs/design.md](docs/design.md) — Protocol and architecture design
- [docs/always-on-hosting.md](docs/always-on-hosting.md) — Background host supervision details

---

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) and [MIT](LICENSE-MIT).
