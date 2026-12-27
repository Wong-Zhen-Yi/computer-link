@AGENTS.md

Other Claude notes

Computer Link (formerly Open Remote Desktop, ORD) provides remote desktop and file transfer between your own computers. A single binary, `computer-link` (installed as the terminal command `cl`; `PROGRAM` and `COMMAND` in `src/lib.rs`), is the host, client, launcher GUI, setup tool and Chrome native-messaging companion. Linux X11 is the primary target. The Windows and macOS paths are experimental and only partly tested. `docs/design.md` is the design doc, and `docs/always-on-hosting.md` is the spec for background hosting.

## Commands

```sh
cargo build --release                 # needs GStreamer dev packages (see README "Build")
cargo fmt
bash scripts/check.sh                 # before a commit: fmt, clippy, every test, one at a time
cargo test --lib lan::tests           # while working: one module, or a test name substring
cargo test restart_reopens -- --ignored   # Xvfb-only launcher test
COMPUTER_LINK_SMOKE_ADDR=100.x.y.z:47820 cargo test desktop_sessions -- --ignored  # needs a second host, see README "Tests"
./target/release/computer-link config --check   # report deps/encoders/LAN addresses without changing anything
```

Check and test without `--release`: it compiles this crate at several times the CPU cost and shares nothing with the dev build. Use it only to run, install or time the program. Don't run several cargo commands at once, here or in other worktrees.

`tests/linux_cli.rs` runs the built binary with `HOME` and the `XDG_*` variables pointed at a temp dir, so it never touches the real install.

Running `computer-link config` (without `--check`) installs the build as `~/.local/share/computer-link/bin/computer-link` and offers to restart the background host. **Restarting the host ends any live desktop session**, and the user often controls this machine through Computer Link from Room-PC. Don't restart the installed host without asking. Installing a new copy is enough: the background host and the launcher restart onto it by themselves once nobody is connected (`update::Program`), and the launcher also builds new commits from `origin/main` by itself.

## Architecture

- **Process model.** `lib.rs` dispatches clap subcommands (`src/main.rs` only calls it). On Linux, `computer-link background-host --login` (started through XDG autostart) supervises the `computer-link host --managed` child (`hosting.rs`). Foreground hosts, the launcher and the supervisor coordinate over a per-user Unix socket and lock (`hosting::Control`). The launcher (`gui.rs`, eframe/egui) enforces a single instance (`launcher.rs`). It runs each outgoing session (`computer-link connect`) as a **child process**, and reads that child's log lines to show status (`interpret_session`). If you change client log messages, check `interpret_session` and the `connected to ` prefix it parses.
- **Transport.** Everything uses one QUIC connection (`quinn`) on UDP 47820. The control bidi stream carries `Hello` → `Reply`, then `ClientControl` messages. Video is a uni stream of length-prefixed H.264 frames, input is another uni stream, and audio is Opus in datagrams. Messages are serialized with `postcard`, which encodes enum variants **by index**. Only append new `Request`/`Reply` variants. Never reorder or remove them: keep obsolete ones as placeholders, the way `EthernetPair` and `Library(Retired)` are kept. `proto::VERSION` must match exactly between client and host.
- **Access control.** The host binds `0.0.0.0:port` (`host.rs::listen`) and branches on the source IP in `handle`:
  - **Tailscale address (100.64/10).** `tailnet::authorize` (tailscale whois) must report an untagged device owned by the host's own user. TLS doesn't authenticate anything here; WireGuard does (`net::TailnetVerifier` accepts any certificate).
  - **LAN address (private or link-local, `lan::is_lan`).** No identity is checked. A desktop session or file transfer uses `Request::LanSession` or `Request::LanFiles` with a single-use ticket (20 s lifetime) that the host issued earlier over Tailscale (`Request::LanPair`, which also returns the host's LAN addresses and certificate). The client pins that certificate (`net::lan_client`). `LanPair` also hands out a long-lived per-device LAN key (`proto::LanAccess` extension, `lan::saved`). The viewer saves it with the addresses and certificate and uses it in place of a ticket when Tailscale can't reach the host, so the LAN keeps working when either computer is offline. The host keeps its certificate across restarts (`lan-host.json`) for this.
  - **Anything else** is refused.
- **Client routing.** `client::connect` picks the path from `lan::Route` (`--via auto|lan|tailscale`, set by the launcher's "Connect over" buttons and saved in eframe storage under `route`). Auto pairs over Tailscale, races QUIC connects to every host address that shares a subnet with this machine (`lan::routes`), and falls back to a normal Tailscale `Session` if none of them answer. `client::locate` finds the host on Tailscale or in the saved pairings, and `client::open_lan` uses the saved pairing when Tailscale is down, doesn't list the host, reports it offline, or pairing fails.
- **Host lifecycle.** The endpoint starts without waiting for Tailscale, so paired LAN viewers can connect while it is down. `follow_tailscale` updates the identity in place, and the endpoint is rebuilt only when a different Tailscale user signs in. Only one desktop session runs at a time (the `busy` flag). Startup tries each encoder in turn within a shared 12 s budget (`START_BUDGET`) so the client's 15 s reply timeout still holds. Standalone file transfers run independently of the desktop session slot.
- **Media.** `media.rs` holds the per-OS GStreamer pipeline strings and the encoder/decoder candidate lists. `profile.rs` holds the presets: Work and Game are the same preset, and Video is hidden and adds a playout delay.
- **Setup.** `config.rs` has a shared check flow plus `linux`/`windows`/`other` modules. It never changes the system without confirming first (or `--yes`). It manages the ufw rule, the Windows Firewall rule (`netsh`, elevated through PowerShell), PATH entries and the Chrome companion registration (`chrome.rs`; the extension lives in `chrome-extension/`).

## Conventions

- GitHub Actions is off on purpose and stays off, so nothing is tested automatically. After changing `src/display_topology/windows/`, run on a Windows computer with several displays: `cargo test --lib display_topology` and `cargo test --lib windows_accepts_every_set_of_displays -- --ignored --nocapture` (asks Windows, changes nothing). If you can't, say so.
- When behaviour changes, update `README.md` (user-facing) and `docs/design.md` (code table and connection design).
- Direct LAN sessions and file transfers need a credential the host issued over Tailscale: a single-use ticket or a saved per-device LAN key. Never accept LAN connections without one, but don't make the LAN path depend on Tailscale being reachable at connect time.
- The project was called Open Remote Desktop (ORD). Names other machines see keep the old spelling on purpose: the ALPN `ord/1`, the certificate name `ord`, the `x-ord-power-agent` header and the `.ord-` partial file prefix. Code that migrated installs from before the rename has been removed; don't add it back.

## Agent skills

### Issue tracker

Use GitHub Issues for specs and tickets. See `docs/agents/issue-tracker.md`.

### Triage labels

Use the default triage labels. See `docs/agents/triage-labels.md`.

### Domain docs

Use the single-context layout. See `docs/agents/domain.md`.
