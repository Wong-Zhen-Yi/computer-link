# Design

## Goal

A remote desktop app for work, gaming and video watching between my own devices
over Tailscale or the LAN. Hosts: Linux, Windows and macOS. A
fresh codebase with its own streaming pipeline, built on standard libraries.

Out of scope: connections over the public internet, our own relay or NAT
traversal, support sessions for other people, mobile and browser clients.

## Status

| Milestone | State |
| --- | --- |
| 1. Picture: capture, encode, QUIC, display | Done on Linux X11 |
| 2. Control: keyboard, mouse, device list, tailnet identity check | Done on Linux X11 |
| 3. Sound and desktop presets | Done on Linux |
| 4. Windows host and client | Code written, never built or run |
| 5. macOS host and client | Code written, never built or run; no desktop audio |
| 6. Clipboard, file transfer, controllers, Wayland | Not started |
| App window (launcher GUI) | Done on Linux X11 |
| Background hosting and Video | Implemented for Linux X11, with two-device verification pending |

Tested on one Linux machine (Ryzen 5 5600, RTX 3060, XFCE on X11), connecting
to itself through its Tailscale address, with the host on a virtual display for
input tests. Not yet tested between two machines.

## Code

| File | Purpose |
| --- | --- |
| `src/main.rs` | Launcher and CLI commands |
| `src/gui.rs` | Launcher, host controls, device list and library browser |
| `src/hosting.rs`, `src/settings.rs` | Background host supervision, local control, startup registration and shared settings |
| `src/tailnet.rs`, `src/net.rs` | Tailscale identity and QUIC transport |
| `src/lan.rs` | LAN addresses, connection routes and one-time session tickets |
| `src/proto.rs`, `src/profile.rs` | Wire framing and desktop presets |
| `src/media.rs`, `src/host.rs`, `src/client.rs` | Desktop capture, audio, input and playback |
| `src/library.rs`, `src/player.rs` | Media listing, original file streaming, FFmpeg transcoding and playback |

## Stack

| Part | Choice |
| --- | --- |
| Media | GStreamer (`gstreamer-rs`), H.264 video, Opus audio |
| Transport | QUIC (`quinn`) |
| Client window | `winit`; GStreamer draws into it through `VideoOverlay` |
| Launcher | `eframe`/`egui` (glow renderer); runs outgoing sessions as child processes |
| Input injection | `enigo` (XTEST, `SendInput`, `CGEvent`) |
| Discovery | `tailscale status`, then a probe of the app's port |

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

## Known limits

- Latency will trail Moonlight until frame pacing, loss recovery and bitrate
  control have been tuned.
- Multi-monitor Linux hosts stream the whole X screen.
- Login screens, Windows administrator prompts and Wayland need extra work.
- macOS requires screen recording and accessibility permission, and must be
  built and tested on a Mac.
- Simulated wheel clicks (for example from `xdotool`) scroll twice because winit
  reports both press and release; real mouse wheels are unaffected.
