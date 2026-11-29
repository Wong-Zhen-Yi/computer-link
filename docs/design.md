# Design

## Goal

A remote desktop app for work, gaming and video watching between my own devices
on one Tailscale tailnet. Hosts: Linux, Windows and macOS. A fresh codebase with
its own streaming pipeline, built on standard libraries.

Out of scope: connections from outside the tailnet, our own relay or NAT
traversal, support sessions for other people, mobile and browser clients.

## Status

| Milestone | State |
| --- | --- |
| 1. Picture: capture, encode, QUIC, display | Done on Linux X11 |
| 2. Control: keyboard, mouse, device list, tailnet identity check | Done on Linux X11 |
| 3. Sound and the three profiles | Done on Linux |
| 4. Windows host and client | Code written, never built or run |
| 5. macOS host and client | Code written, never built or run; no desktop audio |
| 6. Clipboard, file transfer, controllers, Wayland | Not started |
| App window (launcher GUI) | Done on Linux X11 |

Tested on one Linux machine (Ryzen 5 5600, RTX 3060, XFCE on X11), connecting
to itself through its Tailscale address, with the host on a virtual display for
input tests. Not yet tested between two machines.

## Code

| File | Purpose |
| --- | --- |
| `src/main.rs` | Commands: `gui` (default), `host`, `connect`, `devices`, `check` |
| `src/gui.rs` | Launcher window (egui): hosting, device list, sessions, activity log |
| `src/tailnet.rs` | Tailscale CLI: status, peer lookup, `whois` identity check |
| `src/net.rs` | QUIC endpoints and transport settings |
| `src/proto.rs` | Wire messages and framing |
| `src/profile.rs` | Work, game and video settings |
| `src/media.rs` | GStreamer pipelines and element choices per OS |
| `src/host.rs` | Accepting sessions, sending video and audio, injecting input |
| `src/client.rs` | Window, playback, input capture |

## Stack

| Part | Choice |
| --- | --- |
| Media | GStreamer (`gstreamer-rs`), H.264 video, Opus audio |
| Transport | QUIC (`quinn`) |
| Client window | `winit`; GStreamer draws into it through `VideoOverlay` |
| Launcher | `eframe`/`egui` (glow renderer); runs host and sessions as child processes |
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

The host tries each available encoder in order and keeps the first one that
produces a frame within five seconds.

## Connection

- The client opens a control stream and sends `Hello` with the profile. The host
  starts capture, then replies with the screen size, encoder and whether audio
  is on.
- Video goes over one reliable QUIC stream, one length-prefixed H.264 access
  unit per frame. The design originally planned datagrams for video; a reliable
  stream avoids having to build loss recovery for multi-packet frames.
- To keep delay from building up, the host bounds the queue between encoder and
  network, uses a 1 MB QUIC send window, and drops a frame when it is older
  than the profile allows (80 ms game, 250 ms work, 400 ms video). After a drop
  it skips delta frames and forces a keyframe.
- Audio uses QUIC datagrams: 10 ms Opus packets, with loss concealed by the
  decoder.
- Input uses a client-to-host stream. Keys travel as physical key codes, so
  games and keyboard layouts behave like a local keyboard. Absolute mouse
  positions are sent as fractions of the host screen. A captured mouse sends
  relative motion.
- Timing: every packet carries the host's session clock. The client maps it onto
  its own clock using the least-delayed packet seen, so audio and video share a
  timeline. The video profile adds 120 ms and plays frames on schedule; the
  other profiles show frames as soon as they are decoded.

## Launcher

The launcher starts `ord host` and one `ord connect` per session as child
processes, because a process can own only one windowing event loop, and so a
failing session can't take down the launcher or other sessions. It reads their
log output to show status and stats. Stopping sends SIGINT (the host closes its
QUIC endpoint so clients notice at once; a client says goodbye to its host) and
force-kills after two seconds. On Windows it force-kills straight away, so a
connected client only notices when its 10-second idle timeout runs out.

## Access control

- The host listens only on its Tailscale IPv4 address.
- Before the QUIC handshake, the host runs `tailscale whois` on the source
  address and refuses the connection unless the device is untagged and signed
  in as the host's own user.
- The client connects only to Tailscale addresses (100.64.0.0/10,
  fd7a:115c:a1e0::/48) and accepts the host's self-signed certificate.
  WireGuard authenticates both ends, so TLS here only carries QUIC.

## Next steps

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
