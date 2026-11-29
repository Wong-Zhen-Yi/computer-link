# Open Remote Desktop 2

Remote desktop between your own computers on one Tailscale tailnet, for work,
gaming and watching video. One program, `ord`, acts as host or client.

Status: working on Linux (X11) as host and client. Windows and macOS code paths
are written but have not been built or tested yet. See [docs/design.md](docs/design.md).

## How it works

- The host captures the screen and system audio with GStreamer, encodes video as
  H.264 (NVENC, VA-API, Quick Sync, AMF, Media Foundation or VideoToolbox when
  available, x264 otherwise) and audio as Opus.
- Video, audio and input travel over one QUIC connection on UDP port 47820.
- The host listens only on its Tailscale address and asks Tailscale who each
  connecting device belongs to. Only untagged devices signed in as the same
  Tailscale user get in. There are no passwords or pairing codes.

## Use

Run `ord` with no arguments to open the app window:

- **This computer:** Start or stop hosting, pick an encoder, and see who is
  connected.
- **Your devices:** every device signed in to your tailnet, its network path
  (direct or relayed), and whether it's hosting. Pick Work, Game or Video, then
  Connect. Devices are checked again every 15 seconds.
- **Sessions:** each open session with live frame rate, bitrate and delay, and
  a Disconnect button.
- **Activity:** the log from hosting and every session.

Hosting and each session run as separate `ord` processes started by the window.
Closing the window stops them.

The same features are available from the command line. On the computer you
want to control:

```sh
ord host
```

On the computer you're sitting at:

```sh
ord devices                          # your devices and which ones are hosting
ord connect room-pc                  # work profile (default)
ord connect room-pc --profile game   # lowest delay, captures the mouse on click
ord connect room-pc --profile video  # smooth playback, ~120 ms buffer
```

`ord check` shows the encoders and decoders found on this computer.

| Shortcut | Action |
| --- | --- |
| Ctrl+Alt+G | Capture or release the mouse |
| Ctrl+Alt+F | Fullscreen |
| Ctrl+Alt+Q | Disconnect |

The client prints frame rate, bitrate, round-trip time and frame jitter every
five seconds, and warns if Tailscale is relaying traffic instead of connecting
directly (relayed traffic adds delay, which matters most for gaming).

| Profile | Frame rate | Video bitrate | Playback |
| --- | --- | --- | --- |
| work | 30 | 12 Mbit/s | immediate |
| game | 60 | 30 Mbit/s | immediate, mouse captured |
| video | 60 | 20 Mbit/s | 120 ms buffer, even pacing |

Options: `--port` on every command, `ord host --encoder x264enc` and
`ord connect --decoder avdec_h264` to force an element, `ord connect --view-only`
to watch without sending input. `RUST_LOG=ord=debug` shows more detail.

## Build

Install Rust from [rustup.rs](https://rustup.rs), then GStreamer for your OS.

**Linux (Ubuntu/Debian)**

```sh
sudo apt install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libgstreamer-plugins-bad1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-gl gstreamer1.0-x gstreamer1.0-pulseaudio
cargo build --release
```

The host must run inside an X11 desktop session. Wayland is not supported yet.
NVIDIA hardware encoding comes from `gstreamer1.0-plugins-bad` with the
proprietary driver.

**Windows** (untested): install the GStreamer MSVC 64-bit runtime and
development packages (1.26 or newer) from gstreamer.freedesktop.org, add
`C:\gstreamer\1.0\msvc_x86_64\bin` to `PATH`, set `PKG_CONFIG_PATH` to
`C:\gstreamer\1.0\msvc_x86_64\lib\pkgconfig`, install `pkg-config`, then
`cargo build --release`. Allow `ord.exe` through Windows Firewall when asked.

**macOS** (untested): `brew install gstreamer pkg-config`, then
`cargo build --release`. The host needs Screen Recording and Accessibility
permission. Desktop audio capture is not implemented on macOS yet.

## Tests

```sh
cargo test
```
