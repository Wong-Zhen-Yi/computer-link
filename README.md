# Open Remote Desktop 2

Remote desktop between your own computers over Tailscale or your LAN, for work, gaming and watching video. One program, `ord`, acts as host or
client.

Linux X11 is the implementation target for background hosting and Video. The
Windows and macOS desktop hosts are experimental. See [docs/design.md](docs/design.md).

## How it works

- The host captures the screen and system audio with GStreamer, encodes video as
  H.264 (NVENC, VA-API, Quick Sync, AMF, Media Foundation or VideoToolbox when
  available, x264 otherwise) and audio as Opus.
- Video, audio and input travel over one QUIC connection on UDP port 47820.
- Only untagged devices signed in as the same Tailscale user get in. Devices
  always pair over Tailscale. When both are on the same LAN, the desktop
  session then streams directly over the LAN, skipping Tailscale. See
  [LAN sessions](#lan-sessions).
- Phones and tablets have no ORD app and can't host. They open a web page that
  the host serves, in Chrome, after scanning a QR code. See
  [Phones and tablets](#phones-and-tablets).

## Set up

`ord config` checks everything ORD needs on a computer and sets up what is
missing. Run it after building, after updating ORD, or whenever something stops
working. It reports each item as `ok`, `warn` (an optional feature is missing)
or `FAIL` (ORD needs it).

| Check | What `ord config` does |
| --- | --- |
| GStreamer plugins for hosting, viewing and Video | Installs missing plugins with `apt-get` on Debian and Ubuntu, or `winget` on Windows |
| FFmpeg with libx264, for Video transcoding | Installs FFmpeg with `apt-get` or `winget` |
| Tailscale | Installs it, starts its service and signs in |
| Firewall | Allows UDP 47820 (desktop sessions) and TCP 47820 (the phone app) on Tailscale in ufw. On Windows, adds a UDP rule for `ord.exe` that accepts Tailscale and local subnet addresses, and a TCP rule that accepts Tailscale only |
| Phone access | Reports whether the host is serving the phone app, or why not |
| ORD install (Linux) | Installs a per-user copy, the `ord` terminal command and hosting at X11 sign-in |
| Background host (Linux) | Reports its state. After an update, offers to restart it on the new version |
| Chrome companion | Registers the Chrome extension's companion when Chrome is installed |
| ORD on Path (Windows) | Adds the folder holding `ord.exe` to your user Path so `ord` works in a new terminal |
| GStreamer on Path (Windows) | Adds GStreamer to your Windows Path so Chrome and shortcuts can start ORD |
| Desktop session, kernel, encoders, decoders, LAN addresses | Reports what it finds |

ORD's own per-user files are set up without asking. Before any system change,
such as installing a package, `ord config` shows the command and asks first. Use
`ord config --yes` to skip the questions, or `ord config --check` to only report.
Without a terminal to answer in, it only reports system changes.

**Linux X11** — After building, run `./target/release/ord config` from your X11
session. Open a new terminal and run `ord` to open the launcher. If the terminal
still cannot find it, run `~/.local/bin/ord` or add that directory to your
shell's `PATH`. In a terminal without a graphical session, `ord` shows the
available commands. `ord devices` and `ord config` work without a window.

The background host starts through XDG Autostart in an active X11 session.
Rerunning `ord config` keeps your saved port, encoder and startup preference.
Sign in to Tailscale with the same user on every device. `ord uninstall` stops
the installed host and removes the executable, startup entry and Chrome
companion. It keeps your preferences and shared-folder settings. The background
host log is in
`${XDG_DATA_HOME:-$HOME/.local/share}/open-remote-desktop/host.log`.

**Windows** — Put `ord.exe` next to [**Setup ORD.cmd**](Setup%20ORD.cmd) and
double-click the setup file. It also finds `target\release\ord.exe` if you
built ORD from source. If GStreamer is missing, ORD cannot start, so the setup
file offers to install it with `winget` first, then runs `ord config`. Use the
same Windows account you use for Chrome. Windows asks for administrator
permission only to add the firewall rule. Setup adds the folder holding
`ord.exe` to your user Path, so open a new Command Prompt or PowerShell window
and run `ord` to open the launcher. Keep `ord.exe` in place after setup. If you
move it, run the setup file again. `.\ord.exe uninstall` removes the
Chrome companion and offers to remove the firewall rule.

## Updates

When you built ORD from a git clone, typing `ord` in a terminal checks for a
newer version and missing dependencies before it opens the launcher:

```
Checking for updates and dependencies. To skip this, run `ord --skip-checks` or set ORD_SKIP_CHECKS=1.
[    ] ORD update         2 new commits on origin/master (8ec327c to b3994d5). Building it
[ ok ] ORD update         installed b3994d5 at C:\...\target\release\ord.exe
[ ok ] ORD update         updated from 8ec327c to b3994d5
[ ok ] Dependencies       GStreamer, FFmpeg and Tailscale are ready
```

1. It fetches `master` from GitHub in the clone ORD was built from. Your
   clone gets nothing but the fetch. Its branch, files and uncommitted changes
   stay as they are.
2. When `origin/master` has commits that the running build doesn't, it builds
   that commit in a separate worktree, `target/update/src`, with its own build
   folder, `target/update/build`. The first build takes several minutes and
   later ones are incremental. The cargo output shows in the terminal. A build
   that fails isn't retried on each launch. Run `ord update` to retry it.
3. It replaces the program you ran, and on Linux the per-user copy that
   `~/.local/bin/ord` and background hosting use, then opens the new version.
   On Windows the old `ord.exe` is renamed to `ord.exe.old` and deleted by a
   later update.
4. It runs the GStreamer, FFmpeg and Tailscale checks from `ord config --check`
   and prints only what needs attention. Run `ord config` to fix it.

Updates never restart hosting. On Linux the background host keeps running the
previous version until you click **Stop hosting**, then **Start hosting**. If
the launcher is already open, `ord` only brings it forward. Close it to update.
A build that ends while the launcher is open installs the next time you run
`ord`. A build with commits that aren't on `origin/master` is left alone.

`ord update` checks, builds and installs without opening the launcher, and
works without a graphical session. Checks are skipped without a terminal,
for example when you double-click ORD, and with `ord --skip-checks` or
`ORD_SKIP_CHECKS=1`. Without a git clone, `git` or `cargo`, there is nothing
to update from. `ord update` says which one is missing. To reclaim the space,
delete `target/update` and run `git worktree prune`.

## Use

Only one launcher opens per login. Opening ORD again brings the open launcher
to the front.

Opening the launcher, including by double-clicking `ord` or `ord.exe`, also sets
up the `ord` terminal command for your account, so you can run `ord connect`,
`ord devices`, `ord send` and the other commands from a new terminal:

- **Linux** installs a per-user copy if there is none and links
  `~/.local/bin/ord` to it. Run `ord config` to update an existing copy.
- **Windows** adds the folder holding `ord.exe` to your user Path. Keep
  `ord.exe` where it is, or open it again from its new folder.
- **macOS** links `~/.local/bin/ord` to the program and adds `~/.local/bin` to
  your shell's login profile (`~/.zprofile` for zsh) if it isn't there.

A link or file at `~/.local/bin/ord` that belongs to another program is left
alone.

Running `ord` from a terminal opens the launcher in the background and returns
the prompt, and the launcher keeps running after you close the terminal. Run
`ord gui --foreground` to keep it attached and print its log in the terminal.
Run `ord restart` from your desktop terminal to close and reopen the launcher,
also detached from the terminal. Its log is in
`${XDG_DATA_HOME:-$HOME/.local/share}/open-remote-desktop/launcher.log` on Linux and
`%APPDATA%\open-remote-desktop\data\launcher.log` on Windows. Restarting the
launcher ends outgoing sessions opened from that window. Background hosting
continues.

The launcher lists your computers on the left. Pick one, and the rest of the
window acts on it.

- **The device list** groups your computers by hosting status and marks relayed
  Tailscale paths. Filter by name or address with **Ctrl+K**. For a computer that
  is not listed, type its Tailscale name or IP below the list and click
  **Select**. Phones and tablets aren't listed, because they can't host.
- **This computer**, below the list, shows host status and the **Host at
  sign-in** switch. **Stop hosting** ends incoming desktop sessions and file
  playback for the current login. **Start hosting** resumes it. Closing the
  launcher leaves the background host running. **Pair phone** shows the QR code
  for [the phone app](#phones-and-tablets). The gear opens **Settings** for the
  host port, encoder, shared video folders, received files and diagnostics.
- **Connect** opens a desktop session. You can choose a decoder or turn on
  **View only**. **Connect over** picks **Auto** (the default: LAN when
  possible, otherwise Tailscale), **LAN only** or **Tailscale only**. The mouse
  starts uncaptured.
- **Videos** browses and plays files from the selected device even while its
  desktop is in use. On the host, open **Settings → Shared video folders** and
  add an absolute path for each library. Open a title to play it, pause, or
  seek. ORD streams the original when the client can decode it and uses FFmpeg
  on the host as a fallback.
- **Sending files.** Drop files on a session window to send them to the host,
  over the same LAN or Tailscale path as the session. Or drop files on the
  launcher, pick a hosting device, and click **Send** under **Send files**. That
  works even while the device's desktop is in use.
- **Sessions** shows outgoing sessions, file transfers and desktop streaming
  stats. **Activity**, at the bottom, shows session logs.

Both ports default to 47820. Set the client remote port to match the host port.
The launcher refreshes devices every 15 seconds.

Run `ord host` to host in the foreground using the saved port and encoder. To
find a device and open a session, run these commands from the client.

```sh
ord devices
ord connect room-pc
ord connect room-pc --profile game
```

`ord config --check` shows the encoders and decoders found on this computer.

### File transfer

```sh
ord send room-pc report.pdf photos.zip
```

The host saves received files in its Downloads folder (`XDG_DOWNLOAD_DIR` on
Linux). To choose another folder, open **Settings → Received files** in
the host's launcher, enter an absolute path and click **Use folder**. **Use
Downloads** switches back. The change applies to the next file, without
restarting the host. If the chosen folder goes missing (for example, an
unplugged drive), transfers fail instead of recreating it. It never replaces an existing file: a second `report.pdf` is saved as
`report (1).pdf`. Characters that aren't valid in file names on Windows are
replaced with `_`. A transfer that stops part-way leaves nothing behind.
Folders can't be sent yet, so archive them first. Files go one way, from the
viewer to the host. `ord send` connects over Tailscale only, and files are
accepted only from your own Tailscale devices, the same as desktop sessions.

| Shortcut | Action |
| --- | --- |
| Ctrl+Alt+G | Capture or release the mouse |
| Ctrl+Alt+F | Fullscreen |
| Ctrl+Alt+Q | Disconnect |

The client prints frame rate, bitrate, round-trip time and frame jitter every
five seconds, and warns if Tailscale is relaying traffic instead of connecting
directly (relayed traffic adds delay, which matters most for gaming).

Both `--profile work` and `--profile game` select the same preset. It captures
at up to 60 fps, targets 30 Mbit/s for H.264 and 128 kbit/s for Opus, drops
frames older than 80 ms before sending, and plays immediately on the client.

Options: `--port` on every command, `ord host --encoder x264enc` and
`ord connect --decoder avdec_h264` to force an element, `ord connect --view-only`
to watch without sending input. `RUST_LOG=ord=debug` shows more detail.

## LAN sessions

A desktop session pairs over Tailscale, then streams over the LAN when the host
has an address on the same subnet as the viewer. This skips Tailscale's
WireGuard tunnel and its smaller packets (the session stays encrypted by QUIC),
and works on home Wi-Fi, a wired network, or a
direct Ethernet cable between the two computers (their automatic `169.254.x.x`
addresses count as a LAN).

```sh
ord connect room-pc                 # LAN if possible, otherwise Tailscale
ord connect room-pc --via lan       # LAN or fail
ord connect room-pc --via tailscale # Tailscale only
```

The launcher's **Connect over** buttons set the same choice, and Chrome
sessions use the launcher's last choice. The connected line in **Sessions**
shows whether the session uses the LAN or Tailscale.

The host listens on UDP 47820 on all its IPv4 addresses. A connection from a
LAN address is accepted only with a single-use ticket that expires after 20
seconds. The host gives the ticket, its LAN addresses and its TLS certificate
to an authorized viewer over Tailscale, and the viewer checks that certificate
on the LAN connection. Other devices on the LAN cannot start a session.

Both computers need this ORD build. The host's firewall must let UDP 47820 in
from the LAN. On Windows, run `ord config` again to update ORD's rule. With ufw
on Linux, allow the port from your LAN, for example
`sudo ufw allow from 192.168.1.0/24 to any port 47820 proto udp`.

## Phones and tablets

There is no ORD app for Android, iPhone or iPad, and phones and tablets can't
host. Instead, each host serves a small web app that you open in Chrome on the
phone or tablet.

1. Install Tailscale on the phone and sign in with the same account as your
   computers.
2. On the computer you want to use, open the launcher and click **This
   computer → Pair a phone or tablet**.
3. Scan the QR code with the phone's camera and open the link in Chrome.
4. In Chrome's menu, choose **Add to Home screen** (on iPhone and iPad: **Share
   → Add to Home Screen**). ORD then opens full screen, like an app.

The page lists your computers. **Connect** opens a session with the computer
that served the page. For another computer, it opens that computer's own copy
of the page, so phone access must be working there too.

The phone app follows Chrome Remote Desktop's mobile controls:

| | Trackpad mode (default) | Touch mode |
| --- | --- | --- |
| Move the pointer | Drag one finger | Tap or drag where you want it |
| Click | Tap | Tap |
| Right-click | Two-finger tap | Touch and hold, or two-finger tap |
| Middle-click | Three-finger tap | Three-finger tap |
| Drag | Double-tap and hold, then drag | Drag |
| Scroll | Drag two fingers | Drag two fingers (moves around when zoomed in) |
| Zoom | Pinch | Pinch |

The **☰** button opens the session menu: on-screen keyboard, trackpad or touch
mode, extra keys, fit to screen, Ctrl+Alt+Del, full screen, gesture help, view
only and disconnect. Swipe up with three fingers to open the keyboard, and down
to close it. The extra keys bar adds Esc, Tab, arrows, Home/End, Page Up/Down,
Delete, Print Screen and F1–F12. Tap Ctrl, Alt, Shift or ⊞ once to apply it to
the next key or click, or twice to keep it on. Hold an extra key to repeat it.
A hardware keyboard or mouse connected to a tablet works too.

The screen stays on during a session. Leaving Chrome releases any held keys,
and the session ends after two minutes in the background. A dropped connection
reconnects up to three times. The phone app streams at 12 Mbit/s with sound.
Turn off sound, turn on view only or show connection stats on the device list
page. The Android back button closes the menu, then disconnects.

**Requirements.** The page needs a real HTTPS certificate, which Tailscale
issues:

- Turn on **MagicDNS** and **HTTPS Certificates** on the DNS page of the
  Tailscale admin console.
- On Linux, let your user ask Tailscale for certificates:
  `sudo tailscale set --operator=$USER`.
- Use a recent Chrome. On iPhone and iPad, Chrome needs iOS 16.4 or newer to
  decode the video; sound needs a newer iOS release.

Certificates from Let's Encrypt are published in public Certificate
Transparency logs, so the host's MagicDNS name (such as
`room-pc.tail1234.ts.net`) becomes public. Its addresses and services stay
private to your tailnet.

The host listens on TCP 47820 on its Tailscale address only, with the
certificate for its MagicDNS name (for example
`https://room-pc.tail1234.ts.net:47820/`). Only untagged devices signed in as
your Tailscale user get past the TCP connection, the same check as desktop
sessions, and the session socket accepts only the page's own origin. The phone
app takes the same single session slot as a desktop client. The pairing window
and `ord config --check` show why phone access is unavailable if the
certificate can't be issued. The certificate and key are kept in ORD's data
folder under `phone/`.

## Chrome extension on Linux and Windows

The [Chrome extension](chrome-extension/) lists your Tailscale devices and opens
desktop sessions and shared Video libraries in the native ORD app. Chrome and
ORD run on the client computer. Start ORD hosting on the remote computer and
sign in to Tailscale with the same user on both.

1. Set up ORD on the computer running Chrome. On Windows, double-click
   **Setup ORD.cmd**. On Linux, run `ord config`. Both register the companion
   Chrome uses to reach ORD. Administrator access is unnecessary.
2. On `chrome://extensions`, enable **Developer mode**, then click **Load
   unpacked** and select the `chrome-extension` folder. Windows setup opens
   this page the first time.
3. Open **Open Remote Desktop** from Chrome's Extensions menu. Choose
   **Connect** for a desktop session or **Video** to browse shared folders on
   the selected device. Use **View only** to watch a desktop without sending
   keyboard or mouse input. Set **Remote port** to match the host.

The extension talks to ORD through Chrome's native messaging API. It requests
native messaging and local storage permissions. Chrome stores the remote port
and view-only setting locally. Device status in the popup comes from Tailscale.

Keep the ORD executable and extension folder in place after setup. If you
move either one, set up ORD again or load the extension from its new location,
respectively.

On Linux, if Chrome uses a custom user data directory, pass
`ord config --chrome-user-data-dir /path/to/user-data`. Find it in
`chrome://version` as the parent directory of **Profile Path**. To remove the
companion, run `ord uninstall` (with the same directory option, if you set one)
or `.\ord.exe uninstall` on Windows, then remove the extension from Chrome.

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

The background desktop host uses a signed-in X11 desktop session. Video libraries
use Linux 5.6 or newer for safe file access. Install FFmpeg with the `fd:` input
protocol and the `libx264` encoder on the host to enable transcoding. FFmpeg 8
works with this setup. NVIDIA hardware encoding comes from `gstreamer1.0-plugins-bad` with the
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

To exercise the desktop and Video transports end to end, generate a ten-second
test clip and share its folder on a test host with FFmpeg installed.

```sh
gst-launch-1.0 -q videotestsrc num-buffers=240 \
  ! video/x-raw,width=320,height=180,framerate=24/1 \
  ! x264enc speed-preset=ultrafast key-int-max=24 ! h264parse ! mp4mux \
  ! filesink location=test.mp4
ORD_SMOKE_ADDR=100.x.y.z:47820 cargo test video_and_desktop -- --ignored
```

Place the fixture in the first shared library. Run
`video_with_unavailable_desktop` as the test filter to verify that the same
media plays while a host without an accessible X11 display refuses desktop
requests.
