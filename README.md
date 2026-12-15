# Computer Link

Fast, private remote desktop, file transfer, and power control between **your own computers** — over Tailscale first, with direct LAN streaming and offline-internet resilience once paired.

One Rust binary (`computer-link`, installed as `cl`) acts as both host and viewer on Linux, Windows, and macOS.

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

## Why Computer Link?

Computer Link is built specifically for **personal multi-machine setups** (all devices signed in to the same Tailscale user account) — not third-party IT support or public relay servers:

- **Direct LAN after pairing:** devices authenticate over Tailscale, then stream directly over your local Wi-Fi/Ethernet. Once paired, LAN sessions keep working even if your internet goes down.
- **Low-latency Work & Game streaming:** GStreamer H.264 + Opus over a single QUIC connection (UDP 47820), preferring NVENC / platform hardware encoders. On Linux X11, shared-memory capture reads the screen without grabbing the X server so games keep their frame rate.
- **Built-in file transfer & 1-to-1 folder sync:** two-pane browser, drag-and-drop, resumable transfers, and scheduled folder backups without opening a desktop session.
- **No-app phone power panel:** sleep, wake (Wake-on-LAN), restart, or shut down your computers from a phone browser over Tailscale.

---

## Platform Feature Matrix

| Feature | Linux (X11) | Linux (Wayland) | Windows | macOS (Apple Silicon & Intel) |
| --- | :---: | :---: | :---: | :---: |
| **Viewer (connect to other hosts)** | Yes | Yes | Yes | Yes |
| **Desktop hosting (60 fps Work / Game)** | Yes | **No** (X11 required) | Yes | Yes (foreground only) |
| **Background hosting at sign-in** | Yes (XDG Autostart) | **No** (X11 required) | Yes (Startup apps + tray) | **No** (start manually) |
| **Desktop audio capture (as host)** | Yes | — | Yes | Not yet |
| **File transfer & folder sync** | Yes | Yes (as client) | Yes | Yes |
| **Remote power target (sleep/restart/shutdown)** | Yes (systemd) | Yes (systemd) | Yes | Limited (client/WoL) |
| **Game controllers (as host)** | Yes (`uinput`) | — | Yes (ViGEmBus) | No |
| **Choose Monitor layout apply** | Yes | — | Yes | Read-only |
| **Virtual displays** | Yes (CustomEDID) | — | In progress (`#31`) | No |

> [!IMPORTANT]
> **Linux Wayland users:** Hosting requires an **X11 desktop session**. Ubuntu 24.04+, Fedora, and modern GNOME/KDE default to Wayland. You can still use Computer Link on Wayland to **view** other computers; to **host** from Linux, sign out and choose **Ubuntu on Xorg** / **GNOME on Xorg** / **Plasma (X11)** from the gear/session menu on the login screen.

---

## Before You Start (Requirements)

1. **Tailscale account:** Install and sign in to [Tailscale](https://tailscale.com) with the **same personal account** on every computer you want to connect.
2. **Rust toolchain:** Rust 2024 edition (`rustc` 1.85+ via [rustup.rs](https://rustup.rs)).
3. **GStreamer runtime & dev packages:**
   - **Linux (Debian/Ubuntu):** `sudo apt-get install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav pkg-config` (other distros: install the equivalent GStreamer 1.0 dev + base/good/bad/ugly/libav packages).
   - **macOS:** Homebrew (`brew install gstreamer pkg-config`) — handled automatically by `Setup Computer Link.command`.
   - **Windows:** GStreamer 1.24+ MSVC runtime & development installers + Visual Studio C++ Build Tools — handled automatically by `Setup Computer Link.cmd` via `winget`.
4. **Network:** UDP `47820` (desktop & file transfers) and TCP `47820` (phone power panel) allowed over Tailscale (`cl config` offers to configure `ufw` on Linux and Windows Firewall).

---

## Install & Build

Pre-built signed release binaries are not published yet; install by building from this public repository:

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

## FAQ & Troubleshooting

- **Why is "Start hosting" disabled on Linux?**
  You are likely in a Wayland session (`echo $XDG_SESSION_TYPE`). Sign out and pick an **X11 / Xorg** session at the login screen. Viewing other computers still works from Wayland.
- **Tailscale says "You're not signed in to Tailscale" or "Incoming blocked":**
  Click the **Sign in** button or the Tailscale pill in the top bar to sign in and turn off Shields Up (`tailscale set --shields-up=false`).
- **One computer updated and the other won't connect:**
  Source builds track rolling `main`, and protocol changes require both computers to be on compatible builds. Run `cl update` (or `cl update --force` to rebuild cleanly) on both machines. Active sessions are never interrupted automatically — the launcher waits until sessions close or you click **Restart to update**.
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
