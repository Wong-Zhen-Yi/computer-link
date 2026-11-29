# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

ORD (Open Remote Desktop 2) is a Rust remote desktop for your own devices, used for work, gaming and video. A single binary, `ord` (installed as the terminal command `cl`; `main::COMMAND`), is the host, client, launcher GUI, setup tool and Chrome native-messaging companion. Linux X11 is the primary target. The Windows and macOS paths are experimental and only partly tested. `docs/design.md` is the design doc, and `docs/always-on-hosting.md` is the spec for background hosting.

## Commands

```sh
cargo build --release                 # needs GStreamer dev packages (see README "Build")
cargo fmt && cargo clippy --release --all-targets
cargo test --release                  # unit tests + tests/linux_cli.rs
cargo test --release lan::tests       # one module; or a test name substring
cargo test restart_reopens -- --ignored   # Xvfb-only launcher test
ORD_SMOKE_ADDR=100.x.y.z:47820 cargo test video_and_desktop -- --ignored  # needs a second host, see README "Tests"
./target/release/ord config --check   # report deps/encoders/LAN addresses without changing anything
```

`tests/linux_cli.rs` runs the built binary with `HOME` and the `XDG_*` variables pointed at a temp dir, so it never touches the real install.

Running `ord config` (without `--check`) installs the build as `~/.local/share/open-remote-desktop/bin/ord` and offers to restart the background host. **Restarting the host ends any live desktop session**, and the user often controls this machine through ORD from Room-PC. Don't restart the installed host without asking.

## Architecture

- **Process model.** `main.rs` dispatches clap subcommands. On Linux, `ord background-host --login` (started through XDG autostart) supervises the `ord host --managed` child (`hosting.rs`). Foreground hosts, the launcher and the supervisor coordinate over a per-user Unix socket and lock (`hosting::Control`). The launcher (`gui.rs`, eframe/egui) enforces a single instance (`launcher.rs`). It runs each outgoing session (`ord connect`) as a **child process**, and reads that child's log lines to show status (`interpret_session`). If you change client log messages, check `interpret_session` and the `connected to ` prefix it parses.
- **Transport.** Everything uses one QUIC connection (`quinn`) on UDP 47820. The control bidi stream carries `Hello` → `Reply`, then `ClientControl` messages. Video is a uni stream of length-prefixed H.264 frames, input is another uni stream, and audio is Opus in datagrams. Messages are serialized with `postcard`, which encodes enum variants **by index**. Only append new `Request`/`Reply` variants. Never reorder or remove them: keep obsolete ones as placeholders, the way `EthernetPair` and `Library(Retired)` are kept. `proto::VERSION` must match exactly between client and host.
- **Access control.** The host binds `0.0.0.0:port` (`host.rs::listen`) and branches on the source IP in `handle`:
  - **Tailscale address (100.64/10).** `tailnet::authorize` (tailscale whois) must report an untagged device owned by the host's own user. TLS doesn't authenticate anything here; WireGuard does (`net::TailnetVerifier` accepts any certificate).
  - **LAN address (private or link-local, `lan::is_lan`).** No identity is checked. The connection is accepted only with `Request::LanSession` carrying a single-use ticket (20 s lifetime) that the host issued earlier over Tailscale (`Request::LanPair`, which also returns the host's LAN addresses and certificate). The client pins that certificate (`net::lan_client`).
  - **Anything else** is refused.
- **Client routing.** `client::connect` picks the path from `lan::Route` (`--via auto|lan|tailscale`, set by the launcher's "Connect over" buttons and saved in eframe storage under `route`). Auto pairs over Tailscale, races QUIC connects to every host address that shares a subnet with this machine (`lan::routes`), and falls back to a normal Tailscale `Session` if none of them answer.
- **Host lifecycle.** The listener loop waits for Tailscale, then rebuilds the endpoint when the Tailscale identity or address changes. Only one desktop session runs at a time (the `busy` flag). Startup tries each encoder in turn within a shared 12 s budget (`START_BUDGET`) so the client's 15 s reply timeout still holds. Videos (`src/videos/`, a Rust port of Open Video Stream) is served at `/videos/` on the phone app's HTTPS listener (`web.rs`), so only Tailscale-authorized peers reach it, and it doesn't take the session slot. One `Videos` instance outlives listener generations.
- **Media.** `media.rs` holds the per-OS GStreamer pipeline strings and the encoder/decoder candidate lists. `profile.rs` holds the presets: Work and Game are the same preset, and Video is hidden and adds a playout delay.
- **Setup.** `config.rs` has a shared check flow plus `linux`/`windows`/`other` modules. It never changes the system without confirming first (or `--yes`). It manages the ufw rule, the Windows Firewall rule (`netsh`, elevated through PowerShell), PATH entries and the Chrome companion registration (`chrome.rs`; the extension lives in `chrome-extension/`).

## Conventions

- When behaviour changes, update `README.md` (user-facing) and `docs/design.md` (code table and connection design).
- Tailnet-only access is a deliberate design goal. Plain-LAN streaming is allowed only behind the Tailscale-issued ticket. Don't add unauthenticated listeners.
