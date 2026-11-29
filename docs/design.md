# Design

## Goal

A remote desktop app for work, gaming and video watching between my own devices
over Tailscale or the LAN. Hosts: Linux, Windows and macOS. A
fresh codebase with its own streaming pipeline, built on standard libraries.

Out of scope: connections over the public internet, our own relay or NAT
traversal, support sessions for other people, native mobile apps and phone or
tablet hosts. Phones and tablets use the web app the host serves (see Phone web
app).

## Status

| Milestone | State |
| --- | --- |
| 1. Picture: capture, encode, QUIC, display | Done on Linux X11 |
| 2. Control: keyboard, mouse, device list, tailnet identity check | Done on Linux X11 |
| 3. Sound and desktop presets | Done on Linux |
| 4. Windows host and client | Code written, never built or run |
| 5. macOS host and client | Code written, never built or run; no desktop audio |
| 6. Clipboard, file transfer, controllers, Wayland | File transfer (viewer to host) done on Linux; the rest not started |
| App window (launcher GUI) | Done on Linux X11 |
| Background hosting and Video | Implemented for Linux X11, with two-device verification pending |
| Phone web app and QR pairing | Code written and unit-tested; not yet tried on a phone |

Tested on one Linux machine (Ryzen 5 5600, RTX 3060, XFCE on X11), connecting
to itself through its Tailscale address, with the host on a virtual display for
input tests. Not yet tested between two machines.

## Code

| File | Purpose |
| --- | --- |
| `src/main.rs` | Launcher and CLI commands |
| `src/launcher.rs`, `src/terminal.rs` | Single-instance launcher, `ord restart`, and adding the `ord` terminal command when the launcher opens |
| `src/update.rs`, `build.rs` | Updating from GitHub before a plain `ord` opens the launcher, and `ord update` |
| `src/gui.rs` | Launcher state: device probing, host control, outgoing session processes and settings changes |
| `src/gui/` | Launcher window: layout (`view.rs`), host settings and phone pairing (`dialogs.rs`), colours and fonts (`theme.rs`), painted controls and icons (`widgets.rs`) |
| `src/hosting.rs`, `src/settings.rs` | Background host supervision, local control, startup registration and shared settings |
| `src/tailnet.rs`, `src/net.rs` | Tailscale identity and QUIC transport |
| `src/lan.rs` | LAN addresses, connection routes and one-time session tickets |
| `src/proto.rs`, `src/profile.rs` | Wire framing and desktop presets |
| `src/media.rs`, `src/host.rs`, `src/client.rs` | Desktop capture, audio, input and playback |
| `src/library.rs`, `src/player.rs` | Media listing, original file streaming, FFmpeg transcoding and playback |
| `src/transfer.rs` | Sending files to a host's Downloads folder (`ord send`, drops on the session window or launcher) |
| `src/web.rs`, `web/` | Phone web app: HTTPS and WebSocket server on the Tailscale address, and the page itself (embedded in the binary) |

## Stack

| Part | Choice |
| --- | --- |
| Media | GStreamer (`gstreamer-rs`), H.264 video, Opus audio |
| Transport | QUIC (`quinn`) |
| Client window | `winit`; GStreamer draws into it through `VideoOverlay` |
| Launcher | `eframe`/`egui` (glow renderer); runs outgoing sessions as child processes |
| Input injection | `enigo` (XTEST, `SendInput`, `CGEvent`) |
| Discovery | `tailscale status`, then a probe of the app's port |
| Phone app | `tokio-rustls` with a `tailscale cert` certificate, a hand-written HTTP/1.1 reader, `tokio-tungstenite`; WebCodecs and Web Audio in the page; `qrcode` in the launcher |

Per-platform pipelines (`src/media.rs`):

| | Linux (X11) | Windows | macOS |
| --- | --- | --- | --- |
| Screen | `ximagesrc` | `d3d11screencapturesrc` | `avfvideosrc` |
| Encode | NVENC, VA-API, QSV, x264 | NVENC, AMF, QSV, MF, x264 | VideoToolbox, x264 |
| Audio | PulseAudio/PipeWire monitor | WASAPI loopback | none yet |
| Decode | NVDEC, VA-API, libav | D3D11, NVDEC, libav | VideoToolbox, libav |
| Display | `glimagesink` | `d3d11videosink` | `glimagesink` |

The host tries available encoders after accepting a desktop request. Encoder
fallback shares the startup deadline so the host can reply within the client's
15-second window.

## Connection

- The host listens on every IPv4 address. It authorizes connections from
  Tailscale addresses using the local Tailscale service. A connection from a
  private or link-local address must redeem a ticket: an authorized viewer
  first asks over Tailscale (`LanPair`) and receives the host's LAN addresses,
  its TLS certificate and a short-lived single-use ticket. The viewer binds to
  each of its own addresses that shares a subnet with the host, verifies the
  host's certificate, and redeems the ticket (`LanSession`) on the first LAN
  connection that answers. Other addresses are refused. In `auto` mode the
  viewer falls back to an ordinary Tailscale session when no LAN path works.
- The client opens a control stream and sends `Hello` with the profile. The host
  starts capture, then replies with the screen size, encoder and whether audio
  is on.
- Video goes over one reliable QUIC stream, one length-prefixed H.264 access
  unit per frame. The design originally planned datagrams for video; a reliable
  stream avoids having to build loss recovery for multi-packet frames.
- To keep delay from building up, the host bounds the queue between encoder and
  network, uses a 1 MB QUIC send window, and drops a frame when it is older
  than the profile allows (80 ms for Work / Game and 400 ms for legacy desktop
  Video). After a drop
  it skips delta frames and forces a keyframe.
- Audio uses QUIC datagrams: 10 ms Opus packets, with loss concealed by the
  decoder.
- Input uses a client-to-host stream. Keys travel as physical key codes, so
  games and keyboard layouts behave like a local keyboard. Absolute mouse
  positions are sent as fractions of the host screen. A captured mouse sends
  relative motion.
- Timing: every packet carries the host's session clock. The client maps it onto
  its own clock using the least-delayed packet seen, so audio and video share a
  timeline. Work / Game plays frames as soon as decoding finishes. The legacy
  desktop Video wire value still adds 120 ms of playout delay.

## Host lifecycle and launcher

On Linux X11, a per-user XDG startup entry runs the supervisor at sign-in.
It restarts the host after an unexpected exit. The supervisor and host coordinate
with foreground starts through a private Unix socket and a per-user lock.
The listener waits for Tailscale and replaces its endpoint when the local
Tailscale address or identity changes. Probe requests use listener state.
Only an authorized desktop request holding the session slot starts capture and
input. Session workers clean up before releasing that slot.

The launcher manages the host through the local socket. It launches each outgoing
desktop connection and Video player in its own process and displays session logs.

When `ord` or `ord gui` starts from a terminal (stdin or stderr is a TTY), it
does not run the window itself. If a launcher is already open it asks that one
to come forward. Otherwise it starts `ord gui --ready-file` in a new session
(`setsid` on Linux, `DETACHED_PROCESS` on Windows) with its output in
`launcher.log`, waits up to 15 s for the ready file, and exits. `ord restart`
uses the same path. `ord gui --foreground` keeps the old attached behaviour.

When the first launcher of a login opens, a background thread makes the `ord`
terminal command available, so opening ORD by double-click is enough to use the
CLI. It changes only per-user files and does nothing once the command exists.
On Linux it installs the per-user copy if there is none and links
`~/.local/bin/ord` to it. An existing copy is left for `ord config` to update,
because that flow can offer to restart a running background host. On Windows
it adds the folder holding `ord.exe` to the user Path. On macOS and other Unix
systems it links `~/.local/bin/ord` to the running program, relinks a dangling
link after ORD moves, and adds `~/.local/bin` to the shell's login profile
unless the profile already mentions it.

## Updates

`build.rs` records the commit (`ORD_COMMIT`) and the main checkout
(`ORD_REPO`, from `git rev-parse --git-common-dir`, so a build in a linked
worktree still points at the user's clone) and adds the short commit to
`ord --version`. It reruns only when `HEAD` or the branch ref changes, so
local edits don't trigger a rebuild.

A plain `ord` in a terminal runs `update::on_launch` before `launcher::open`.
`ord update` runs the same steps without the launcher. The steps:

1. Skip everything without a terminal on stdin and stdout, with
   `--skip-checks` or `ORD_SKIP_CHECKS`, or when a launcher is already open.
   Take `update.lock` in the data directory so two runs don't build at once.
2. `git fetch origin master` in `ORD_REPO`, with `GIT_TERMINAL_PROMPT=0` and
   a 20 s limit. Build only when the running commit is an ancestor of
   `origin/master`. A build with unpushed or unknown commits is left alone.
   `update.json` remembers a commit that failed to build, and a plain `ord`
   doesn't retry it.
3. Build the commit in a detached worktree, `target/update/src`, with
   `CARGO_TARGET_DIR=target/update/build`, and read the binary's path from
   cargo's JSON messages. The user's checkout gets only the fetch: its
   branch, index and uncommitted files aren't touched, which keeps
   work-in-progress out of the installed program. The separate target
   directory is also never locked by a running ORD, which matters on
   Windows. A worktree already at the commit is left as it is, so an
   unchanged commit costs only cargo's freshness check.
4. Check again that no launcher is open, because an open launcher starts its
   sessions from its own program path. Linux would find that file deleted,
   and Windows would start the new file under the old launcher. Then replace
   the running program and, on Linux, the per-user copy. Unix renames a copy
   over the old file. Windows renames the running `ord.exe` to `ord.exe.old`
   (or `.old-N` while an old copy still runs) and deletes those copies on a
   later update. The path stays the same, so the firewall rule, Path entry
   and Chrome registration still apply.
5. Start the new program with the same arguments and `ORD_UPDATED_FROM` set
   (`exec` on Unix, wait-and-exit on Windows). It skips the update, then runs
   `config::check_dependencies`: the GStreamer, FFmpeg, Tailscale and Linux
   session and kernel checks from `ord config`, in check-only mode, printing
   only warnings and problems. Then it opens the launcher detached from the
   terminal, as described above. On Windows the waiting old process exits
   as soon as the launcher is ready.

Updates never restart hosting. The Linux background host keeps its old file
open and runs the previous version until the user stops and starts it, and
the update says so when it is active. Errors are printed and the launcher
opens anyway. Only a failure to start the new program stops `ord`.

## File transfer

Each file uses its own bidirectional QUIC stream, opened by the viewer. The
viewer writes `Upload { name, bytes }`, then exactly `bytes` raw bytes, then
finishes the stream. The host replies `UploadReply::Saved { name }` or
`Failed(reason)`. The folder is `received` in `host.json` (set under **Received
files** in the launcher), or Downloads when unset. The host reads it for each
file and refuses transfers when a chosen folder is missing. These streams
travel in one of two ways:

- on a desktop session's connection, for files dropped on the session window,
  so they follow the session's LAN or Tailscale path;
- on a connection that starts with `Request::Files` (`ord send`, and drops on
  the launcher). This is Tailscale-only, uses the same authorization as
  Libraries, and does not take the session slot.

The host saves into a hidden temporary file in the received-files folder and
checks the length and the end of the stream. It then links the file into place
without replacing an existing name, adding ` (1)`, ` (2)`… before the
extension. It cleans the name first: path separators, characters that aren't
valid on Windows, trailing dots and Windows device names are replaced. A
stream that stops early or carries extra bytes is refused, and its temporary
file is deleted. Either side gives up after 30 seconds without progress.

## Phone web app

Phones and tablets can't host and get no native app. Device lists (launcher,
`ord devices`, the Chrome extension and the phone app) leave out Tailscale
nodes whose OS is Android, iOS or tvOS (`Node::can_host`).

- **Serving.** Next to the QUIC endpoint, each listener generation runs a
  `web::Listener` on TCP at the same port, bound to the Tailscale IPv4 address
  only. It asks `tailscale cert` for the MagicDNS name's certificate (saved
  under `<data dir>/phone/`, private on Unix), retries every 5 minutes on
  failure and re-reads it every 12 hours. Until then it accepts nothing. A
  browser needs a real certificate for a secure context, which WebCodecs and
  the wake lock require.
- **Status.** The listener writes `<data dir>/phone.json` (`url`, `ready`,
  `problem`), and the host removes it when it stops. The launcher's pairing
  window and `ord config` read it, so no control-socket change was needed.
- **Pairing.** The launcher's QR code holds `https://<dns>:<port>/?paired`. The
  page notes the pairing and drops the query. Pairing adds no secret: the
  phone's Tailscale identity is the credential, as for desktop clients.
- **HTTP.** One connection serves several GET requests (keep-alive, 30 s idle).
  The `Host` header must be the MagicDNS name. Responses carry a strict CSP.
  `/api/devices` lists this host and the other hostable devices, probing each
  over QUIC with a 2-second limit.
- **Session.** `/ws` upgrades to a WebSocket after checking `Origin` against
  the page's own origin. It then claims the session slot and starts a
  `host::Desktop` with the hidden `Phone` profile (12 Mbit/s, frames older than
  150 ms dropped). `Desktop` holds capture, audio and the injector, and serves
  QUIC and WebSocket sessions alike. Host to phone: a JSON `accepted`,
  `refused` or `ended` message, then binary packets `[kind][timestamp u64
  LE][keyframe][payload]`, where kind 1 is an Annex B H.264 access unit and
  kind 2 an Opus packet. Phone to host: JSON commands (`move`, `button`,
  `scroll`, `key` with a `KeyboardEvent.code`, `text`, `release`, `keyframe`).
  Text from on-screen keyboards is typed with `enigo.text` (`host::Action::Text`).
  Nothing about the phone session travels over QUIC, so `proto::VERSION` is
  unchanged.
- **Page.** WebCodecs decodes video, with the codec string taken from the SPS.
  It skips to the next keyframe when the decode queue passes three frames.
  Opus goes through `AudioDecoder` into Web Audio with a ~40 ms cushion. Touch
  gestures follow Chrome Remote Desktop's trackpad and touch modes. On-screen
  keyboard input is the difference between successive values of a hidden text
  field, which also covers autocorrect.

## Media libraries

Video uses additional QUIC message variants. The background host reads directory
listings on demand and streams byte ranges from explicitly shared files. The
player hands the original file to GStreamer and can request an H.264/AAC stream
when local decoding fails. Seeking in a transcoded stream opens a new transcode
at the selected timestamp. Libraries share the host's Tailscale authorization
and use the connection independently of the desktop session slot.

## Access control

- The host listens on every IPv4 address. Connections from LAN addresses need
  a ticket issued over Tailscale (see Connection). Other non-Tailscale
  addresses are refused.
- Before the QUIC handshake on a Tailscale address, the host runs `tailscale
  whois` on the source address and refuses the connection unless the device is
  untagged and signed in as the host's own user.
- The phone web app listens on TCP only on the host's Tailscale address and
  runs the same `tailscale whois` check on every TCP connection before TLS.
  Its WebSocket also requires the page's own `Origin`, so another site open on
  an authorized phone can't reach the desktop.
- The client connects only to Tailscale addresses (100.64.0.0/10,
  fd7a:115c:a1e0::/48) and accepts the host's self-signed certificate.
  WireGuard authenticates both ends, so TLS here only carries QUIC.
  On a LAN path the client instead pins the certificate it received over
  Tailscale.

## Next steps

See the [automatic background hosting spec and acceptance checks](always-on-hosting.md).

1. Test between two real machines, starting with Room-PC (Windows), first as a
   client of the Linux host, then as a host.
2. Build and fix the Windows path; check `d3d11screencapturesrc` and extended
   scan codes with `SendInput`.
3. Measure end-to-end latency (glass to glass) and tune NVENC and the send
   window for the game profile.
4. Hide the local cursor in work mode and draw only the host's, or the reverse,
   to avoid two pointers.
5. Clipboard sync, multi-monitor selection, controllers, Wayland portal capture.
6. File transfer from host to viewer, and sending folders.

## Known limits

- Latency will trail Moonlight until frame pacing, loss recovery and bitrate
  control have been tuned.
- Multi-monitor Linux hosts stream the whole X screen.
- Login screens, Windows administrator prompts and Wayland need extra work.
- macOS requires screen recording and accessibility permission, and must be
  built and tested on a Mac.
- Simulated wheel clicks (for example from `xdotool`) scroll twice because winit
  reports both press and release; real mouse wheels are unaffected.
