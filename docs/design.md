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
| 6. Clipboard, file transfer, controllers, Wayland | Desktop text clipboard sync and viewer-to-host file transfer implemented. Controllers and Wayland pending |
| App window (launcher GUI) | Done on Linux X11 |
| Background hosting | Implemented for Linux X11, with two-device verification pending |
| Videos (browser media library) | Ported from Open Video Stream; tested end to end against FFmpeg on Linux, not yet in a browser over Tailscale |
| Phone web app and QR pairing | Direct (IP, self-signed) and MagicDNS links, sessions, rotation and zoom tried in Safari and as a Home Screen app on an iPhone simulator (iOS 27) with Tailscale DNS off; not yet on Android or a real phone |

Tested on one Linux machine (Ryzen 5 5600, RTX 3060, XFCE on X11), connecting
to itself through its Tailscale address, with the host on a virtual display for
input tests. Not yet tested between two machines.

## Code

| File | Purpose |
| --- | --- |
| `src/main.rs` | Launcher and CLI commands |
| `src/launcher.rs`, `src/terminal.rs` | Single-instance launcher, `cl restart`, and adding the `cl` terminal command when the launcher opens |
| `src/update.rs`, `build.rs` | Updating from GitHub before a plain `cl` opens the launcher, `cl update`, and the launcher's Check for updates |
| `src/gui.rs` | Launcher state: device probing, host control, outgoing session processes and settings changes |
| `src/gui/` | Launcher window: layout (`view.rs`), host settings and phone pairing (`dialogs.rs`), Check for updates (`updates.rs`), colours and fonts (`theme.rs`), painted controls and icons (`widgets.rs`) |
| `src/hosting.rs`, `src/settings.rs` | Background host supervision, local control, startup registration and shared settings |
| `src/hosting/windows.rs`, `src/tray.rs` | Windows background hosting: Run-key startup (Task Manager's Startup apps), named-pipe control, a job object for the managed host, and the tray icon |
| `src/tailnet.rs`, `src/net.rs` | Tailscale identity and QUIC transport |
| `src/lan.rs` | LAN addresses, connection routes and one-time session tickets |
| `src/proto.rs`, `src/profile.rs` | Wire framing and desktop presets |
| `src/media.rs`, `src/host.rs`, `src/client.rs` | Desktop capture, audio, input and playback |
| `src/clipboard.rs` | Plain-text clipboard polling and exchange for native desktop sessions |
| `src/videos/` | Videos: library database and scanner (`db.rs`, `scan.rs`, `parse.rs`), playback decisions and delivery (`media.rs`, `ffmpeg.rs`), the JSON API (`api.rs`), request and response types (`http.rs`) and settings (`config.rs`) |
| `src/transfer.rs` | Sending files to a host's received-files folder or a folder the sender picks, over the LAN or Tailscale (`cl send`, drops on the session window or launcher), and listing a host's folders |
| `src/mcp.rs`, `src/agents.rs` | `cl mcp`, the MCP server for coding agents (JSON-RPC over stdio: devices, file sending, sessions, launcher), and registering it with Claude Code and Codex from `cl config` |
| `src/web.rs`, `web/` | Phone web app: HTTPS and WebSocket server on the Tailscale address, and the page itself (embedded in the binary). `web/videos/` is the Videos page |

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
| Videos | `rusqlite` (bundled SQLite), `regex` for name parsing, FFmpeg and ffprobe as child processes; plain JavaScript modules in the page |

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
- After accepting the session, the host offers clipboard sync on the control
  stream. An interactive viewer that supports it opts in and both sides exchange
  length-prefixed plain text on that stream. Each side takes a local baseline
  before publishing changes. The host orders concurrent updates. Older builds
  can still connect using the original handshake.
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

On Windows (`hosting/windows.rs`) the same supervisor and `host --managed` pair
starts from a `CurrentVersion\Run` value (`background-host --login`). The
supervisor frees the console it is started with and shows a tray icon
(`tray.rs`, `tray-icon` on its own Win32 message-loop thread) with the host's
state, Open ORD and Stop hosting. Control uses per-user named pipes
(`\\.\pipe\open-remote-desktop-<user>-host` and `-supervisor`) speaking the same
`S`/`Q` bytes, with a length-prefixed JSON reply so the server can wait for the
client to read before closing. Lock files under `data\run` mark running
processes. The stop marker records the logon session ID (token
`AuthenticationId`), so a stop lasts until the next sign-in. The managed host
runs in a kill-on-close job object, so ending the supervisor ends hosting.

The launcher manages the host through the local socket. It launches each outgoing
desktop connection in its own process and displays session logs.
It sends a desktop connection commands one per line on stdin (`mute`, `unmute`,
`toggle-mute`; `client::read_commands`, skipped when stdin is a terminal). The
client mutes through a `volume` element in its audio pipeline and logs `audio
muted` or `audio unmuted`, which `interpret_session` reads to label the button,
so Ctrl+Alt+M in the window and the launcher's button stay in step.

When `cl` or `cl gui` starts from a terminal (stdin or stderr is a TTY), it
does not run the window itself. If a launcher is already open it asks that one
to come forward. Otherwise it starts `cl gui --ready-file` in a new session
(`setsid` on Linux, `DETACHED_PROCESS` on Windows) with its output in
`launcher.log`, waits up to 15 s for the ready file, and exits. `cl restart`
uses the same path. `cl gui --foreground` keeps the old attached behaviour.

When the first launcher of a login opens, a background thread makes the `cl`
terminal command available, so opening ORD by double-click is enough to use the
CLI. It changes only per-user files and does nothing once the command exists.
On Linux it installs the per-user copy if there is none and links
`~/.local/bin/cl` to it. An existing copy is left for `cl config` to update,
because that flow can offer to restart a running background host. On Windows
it writes a `cl.cmd` shim next to `ord.exe` (a `.cmd`, so it never shadows the
MSVC `cl.exe` that build tools look up) and adds that folder to the user Path.
On macOS and other Unix systems it links `~/.local/bin/cl` to the running
program, relinks a dangling
link after ORD moves, and adds `~/.local/bin` to the shell's login profile
unless the profile already mentions it. The program file stays `ord`; only the
command is `cl` (`main::COMMAND`, also clap's `bin_name`). The `ord` link
earlier versions made is removed when it still points to ORD.

## Updates

`build.rs` records the commit (`ORD_COMMIT`) and the main checkout
(`ORD_REPO`, from `git rev-parse --git-common-dir`, so a build in a linked
worktree still points at the user's clone) and adds the short commit to
`cl --version`. It reruns only when `HEAD` or the branch ref changes, so
local edits don't trigger a rebuild.

A plain `cl` in a terminal runs `update::on_launch` before `launcher::open`.
`cl update` runs the same steps without the launcher. The steps:

1. Skip everything without a terminal on stdin and stdout, with
   `--skip-checks` or `ORD_SKIP_CHECKS`, or when a launcher is already open.
   Take `update.lock` in the data directory so two runs don't build at once.
2. `git fetch origin master` in `ORD_REPO`, with `GIT_TERMINAL_PROMPT=0` and
   a 20 s limit. Build only when the running commit is an ancestor of
   `origin/master`. A build with unpushed or unknown commits is left alone.
   `update.json` remembers a commit that failed to build, and a plain `cl`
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
   session and kernel checks from `cl config`, in check-only mode, printing
   only warnings and problems. Then it opens the launcher detached from the
   terminal, as described above. On Windows the waiting old process exits
   as soon as the launcher is ready.

The launcher's **Check for updates** (`gui/updates.rs`) runs the same steps
on background threads, in two calls. `update::check` takes the lock, fetches
and compares, and ignores `update.json` because the user asked. When a newer
commit is offered, `update::install_from_launcher` builds it, sends each line
of cargo's stderr to the Activity log, and installs it without the
launcher-open check in step 4: the launcher itself is open, and it restarts
straight away by starting the installed program as `cl restart`
(`update::restart_launcher`), which closes this window through
`launcher::Signals` and opens the new one. With an outgoing session running,
it waits for the user to click **Restart to update**, and refuses new
sessions meanwhile, because its own program path is gone.

Updates never restart hosting. The Linux background host keeps its old file
open and runs the previous version until the user stops and starts it, and
the update says so when it is active. Errors are printed and the launcher
opens anyway. Only a failure to start the new program stops `cl`.

## File transfer

Each file uses its own bidirectional QUIC stream, opened by the viewer. The
viewer writes `Upload { name, bytes }`, then exactly `bytes` raw bytes, then
finishes the stream. The host replies `UploadReply::Saved { name }` or
`Failed(reason)`. The folder is the one the sender picked (below), otherwise
`received` in `host.json` (set under **Received
files** in the launcher), or Downloads when unset. The host reads it for each
file and refuses transfers when a chosen folder is missing. These streams
travel in one of two ways:

- on a desktop session's connection, for files dropped on the session window,
  so they follow the session's LAN or Tailscale path;
- on a connection opened for files (`cl send`, and drops on the launcher),
  which does not take the session slot. Over Tailscale it starts with
  `Request::Files`, or `Request::FilesTo { folder }` when the sender picked a
  folder, and uses the same authorization as probes. Over the LAN, the viewer
  first gets a ticket with `Request::LanPair` over Tailscale, exactly as for a
  LAN desktop session, then connects to a shared-subnet address and sends
  `Request::LanFiles { ticket, folder }`. `transfer::Target` picks the path
  from `--via` the way `client::connect` does.

A chosen `folder` is a path on the host. `~` and relative paths start at the
host's home folder, and it must already be a folder (`transfer::chosen_folder`);
the host never creates it. The `Reply::Files` answer carries the folder the
files will go to, so the sender sees it before sending anything. The
launcher's folder picker browses with `Request::Folders { path }` over
Tailscale. The host answers `Reply::Folders(FolderList)` with the folder's
subfolders (hidden ones left out, cut short to fit one message) and shortcuts
to its home, Downloads and received-files folders.

The host saves into a hidden temporary file in the received-files folder and
checks the length and the end of the stream. It then links the file into place
without replacing an existing name, adding ` (1)`, ` (2)`… before the
extension. It cleans the name first: path separators, characters that aren't
valid on Windows, trailing dots and Windows device names are replaced. A
stream that stops early or carries extra bytes is refused, and its temporary
file is deleted. Either side gives up after 30 seconds without progress.

## Coding agents (MCP)

`cl mcp` serves MCP over stdio: one JSON-RPC message per line, with logs on
stderr only. It answers `initialize` with the client's protocol version when it
knows it (2024-11-05 to 2025-11-25) and its newest otherwise, and it offers only
tools. Claude Code and Codex speak the same transport, so one server works for
both. Each `tools/call` runs on its own thread, so a long transfer doesn't hold
up `ping` or `tools/list`. Tool failures come back as `isError` results for the
agent to read. Only unknown tools and methods are JSON-RPC errors.

The tools add no new listener or protocol messages. `list_devices` and
`send_files` call the same code as `cl devices` and `cl send`
(`client::survey`, `transfer::Target`). `start_session` starts a detached
`cl connect`, logs to a file, and waits up to 25 s for the `connected to ` line
or for the process to exit. `open_launcher` is `launcher::open_detached`.

`cl config` registers the server (`agents.rs`). For Claude Code it uses `claude
mcp add --scope user`, because Claude Code keeps rewriting `~/.claude.json`
while it runs. For Codex it edits `config.toml` with `toml_edit`, which keeps
the rest of the file, and replaces it atomically. An entry counts as ORD's only
when its command is a program named `ord`. Any other `ord` entry is left alone,
both when registering and on `cl uninstall`.

## Phone web app

Phones and tablets can't host and get no native app. Device lists (launcher,
`cl devices`, the Chrome extension and the phone app) leave out Tailscale
nodes whose OS is Android, iOS or tvOS (`Node::can_host`).

- **Serving.** Next to the QUIC endpoint, each listener generation runs a
  `web::Listener` on TCP at the same port, bound to the Tailscale IPv4 address
  only. WebCodecs and the wake lock need a secure context, so the page is
  always HTTPS. A rustls `ResolvesServerCert` (`web::Certs`) picks the
  certificate by SNI. A browser opening `https://100.x.y.z:port/` sends no
  SNI and gets a self-signed certificate for the IP (ECDSA, serverAuth, 397
  days, because Apple refuses more than 825). It is saved in
  `<data dir>/phone/ip-certificate.json` so a phone's exception survives
  restarts, and is replaced when the IP changes or a month before it expires.
  The MagicDNS name gets `tailscale cert`'s Let's Encrypt certificate when it
  can be had (retried every 5 minutes, re-read every 12 hours). The listener
  opens with the IP certificate straight away and doesn't wait for it. The
  self-signed certificate authenticates nothing, and doesn't need to: as for
  QUIC (`net::TailnetVerifier`), WireGuard protects the connection and
  `tailnet::authorize` admits only your own devices before TLS.
- **Status.** The listener writes `<data dir>/phone.json` (`url`, the direct
  link; `ready`; `problem`; `named_url`, the MagicDNS link once its certificate
  is in), and the host removes it when it stops. The launcher's pairing window
  and `cl config` read it, so no control-socket change was needed.
- **Pairing.** Like Budget Terminal's mobile access, the pairing window offers
  a direct link, `https://<tailscale ip>:<port>/?paired`, which needs no DNS on
  the phone (the default, with a one-time certificate warning), and a MagicDNS
  link, `https://<dns>:<port>/?paired`, with no warning but needing Use
  Tailscale DNS. Each has a QR code and **Copy link**. The page notes the
  pairing and drops the query. Pairing adds no secret: the phone's Tailscale
  identity is the credential, as for desktop clients.
- **Addresses.** `Host` must be the IP or the MagicDNS name (`web::Names`), and
  the WebSocket's `Origin` must match the address the request used.
  `/api/devices` links to other computers by the same kind of address the page
  was opened by. A Home Screen app keeps its own certificate exceptions apart
  from Safari's, so it warns once more on first launch.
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
  field, which also covers autocorrect. A `ResizeObserver` on the canvas refits
  the picture after rotation, because `resize` can fire before the layout
  settles. Fill screen zooms until the picture covers the screen and keeps
  doing so across rotations, until a pinch or Fit screen.
- **Full screen.** Turning the device sideways during a session arms the
  Fullscreen API, and the next touch on the picture enters it, because
  browsers only allow full screen from a user gesture. Turning back leaves it.
  iPhone Safari has no full screen for pages, so there the page suggests the
  Home Screen app once. An iPhone Home Screen app with a translucent status bar
  shrinks its viewport by the status bar's height when the page has nothing to
  scroll, so during a session `html.in-session` keeps the body at
  `100vh + safe-area-inset-top`.

## Videos

Videos is a port of Open Video Stream, a Node.js media server, into the host.
It replaced the launcher's Video browser and `ord play`, which streamed
original files over QUIC into a GStreamer player.

- **Serving.** `host::listen` opens one `videos::Videos` at startup and shares
  it with every listener generation through `Shared`, so a Tailscale address
  change doesn't interrupt scans or conversions. `web::handle` passes any
  request under `/videos` to `Videos::handle`. Requests reach it only after the
  same `tailnet::authorize` check as the phone app, and `Host` must be the
  MagicDNS name. There are no accounts: watch progress belongs to the item.
- **HTTP.** The web reader keeps bytes that arrive after a request head, reads
  `Content-Length` bodies up to 1 MB (chunked uploads are refused), and
  accepts `GET`, `HEAD`, `POST`, `PUT` and `DELETE` under `/videos`. Responses
  are a byte buffer, a file range (`Content-Length`) or a stream (chunked).
  A write that stalls for 30 minutes ends the connection, since a paused video
  stops reading. The CSP adds `media-src 'self'`.
- **CSRF.** API writes need an `X-Requested-With` header. A page on another
  origin can't add it without a CORS preflight, which the host never answers,
  so only the Videos page can change anything.
- **Library.** `<data dir>/videos/` holds `library.db` (WAL), `config.json`
  and `cache/{thumbs,subs}`. A scan walks each folder on a blocking thread,
  probes new or changed files with ffprobe four at a time, refreshes names and
  sidecar files for unchanged ones, and deletes items whose files are gone,
  but only under folders that are reachable. Scans run at startup, when a
  library is added, edited or rescanned, and every `scanIntervalMinutes`.
- **Playback.** The page reports the codecs and containers it decodes. `decide`
  picks direct play (the file with range support), a copied video stream with
  converted audio, or a full H.264 encode (NVENC, QSV, VA-API, AMF,
  VideoToolbox or x264). The same query always gives the same decision, so
  `/plan` and `/transcode` agree. A copied stream can only start on a keyframe,
  so `/plan` asks ffprobe for it and reports the real start. Conversions write
  fragmented MP4 to stdout, at most `maxTranscodes` at once; the ffmpeg
  process is killed when the response is dropped.
- **Migration.** A new library database adds the folders in `host.json`
  `libraries` (the old shared video folders) as a Movies library.
- **Protocol.** `Request::Library` and `Reply::Library` stay as `Retired`
  placeholders so later variants keep their tags. The host refuses a Library
  request with the Videos address.
- **Launcher and Chrome.** The launcher's Videos card and the Chrome popup open
  `https://<MagicDNS name>:<port>/videos/` in a browser. The Chrome companion
  now lists each device's MagicDNS name for this.

## Access control

- The host listens on every IPv4 address. Connections from LAN addresses need
  a ticket issued over Tailscale (see Connection). Other non-Tailscale
  addresses are refused.
- Before the QUIC handshake on a Tailscale address, the host runs `tailscale
  whois` on the source address and refuses the connection unless the device is
  untagged and signed in as the host's own user.
- The phone web app and Videos listen on TCP only on the host's Tailscale
  address and run the same `tailscale whois` check on every TCP connection
  before TLS.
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
5. Multi-monitor selection, controllers, Wayland portal capture.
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
