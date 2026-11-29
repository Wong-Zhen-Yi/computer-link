# Open Remote Desktop 2

Remote desktop between your own computers over Tailscale or your LAN, for work, gaming and watching video. One program, `ord` (the `cl` terminal command), acts as host or
client.

Linux X11 is the implementation target for background hosting and Videos.
Windows background hosting (Task Manager startup and a tray icon) is new and
experimental, as are the Windows and macOS desktop hosts. See [docs/design.md](docs/design.md).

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
- Each host also serves **Videos**, a movie and TV library you watch in a
  browser on any of your devices. See [Videos](#videos).

## Set up

`cl config` checks everything ORD needs on a computer and sets up what is
missing. Run it after building, after updating ORD, or whenever something stops
working. It reports each item as `ok`, `warn` (an optional feature is missing)
or `FAIL` (ORD needs it).

| Check | What `cl config` does |
| --- | --- |
| GStreamer plugins for hosting and viewing | Installs missing plugins with `apt-get` on Debian and Ubuntu, or `winget` on Windows |
| FFmpeg with libx264, for Videos | Installs FFmpeg with `apt-get` or `winget` |
| Tailscale | Installs it, starts its service and signs in |
| Firewall | Allows UDP 47820 (desktop sessions) and TCP 47820 (the phone app and Videos) on Tailscale in ufw. On Windows, adds a UDP rule for `ord.exe` that accepts Tailscale and local subnet addresses, and a TCP rule that accepts Tailscale only |
| Phone access | Reports whether the host is serving the phone app and Videos, or why not |
| ORD install (Linux) | Installs a per-user copy, the `cl` terminal command and hosting at X11 sign-in |
| Background host (Linux) | Reports its state. After an update, offers to restart it on the new version |
| Background host (Windows) | Adds ORD to Task Manager's Startup apps (unless Host at sign-in is off), starts it and reports its state |
| Chrome companion | Registers the Chrome extension's companion when Chrome is installed |
| Claude Code, Codex | Registers ORD's MCP server (`cl mcp`) with each coding agent that is installed. See [Coding agents](#coding-agents) |
| cl on Path (Windows) | Writes `cl.cmd` next to `ord.exe` and adds that folder to your user Path so `cl` works in a new terminal |
| GStreamer on Path (Windows) | Adds GStreamer to your Windows Path so Chrome and shortcuts can start ORD |
| Desktop session, kernel, encoders, decoders, LAN addresses | Reports what it finds |

ORD's own per-user files are set up without asking. Before any system change,
such as installing a package, `cl config` shows the command and asks first. Use
`cl config --yes` to skip the questions, or `cl config --check` to only report.
Without a terminal to answer in, it only reports system changes.

**Linux X11** — After building, run `./target/release/ord config` from your X11
session. Open a new terminal and run `cl` to open the launcher. If the terminal
still cannot find it, run `~/.local/bin/cl` or add that directory to your
shell's `PATH`. In a terminal without a graphical session, `cl` shows the
available commands. `cl devices` and `cl config` work without a window.

The background host starts through XDG Autostart in an active X11 session.

On Windows, ORD hosts at sign-in from Task Manager's **Startup apps**, where it
is listed as `ord`. It runs without a window and shows an icon in the
notification area (the tray): hover for its status, double-click to open the
launcher, or right-click for **Open ORD** and **Stop hosting**. Turning ORD off
in Task Manager's Startup apps stops it starting at sign-in; turning **Host at
sign-in** back on in the launcher turns it on there too. Startup runs `ord.exe`
from where it is, so keep it in place. The host's log is
`%APPDATA%\open-remote-desktop\data\host.log`.
Rerunning `cl config` keeps your saved port, encoder and startup preference.
Sign in to Tailscale with the same user on every device. `cl uninstall` stops
the installed host and removes the executable, startup entry and Chrome
companion, and ORD's MCP server from Claude Code and Codex. It keeps your
preferences and shared-folder settings. The background
host log is in
`${XDG_DATA_HOME:-$HOME/.local/share}/open-remote-desktop/host.log`.

**Windows** — Put `ord.exe` next to [**Setup ORD.cmd**](Setup%20ORD.cmd) and
double-click the setup file. It also finds `target\release\ord.exe` if you
built ORD from source. If GStreamer is missing, ORD cannot start, so the setup
file offers to install it with `winget` first, then runs `cl config`. Use the
same Windows account you use for Chrome. Windows asks for administrator
permission only to add the firewall rule. Setup adds the folder holding
`ord.exe` to your user Path, so open a new Command Prompt or PowerShell window
and run `cl` to open the launcher. Keep `ord.exe` in place after setup. If you
move it, run the setup file again. `.\ord.exe uninstall` removes the
Chrome companion and ORD's MCP server from Claude Code and Codex, and offers to
remove the firewall rule.

## Updates

When you built ORD from a git clone, typing `cl` in a terminal checks for a
newer version and missing dependencies before it opens the launcher:

```
Checking for updates and dependencies. To skip this, run `cl --skip-checks` or set ORD_SKIP_CHECKS=1.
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
   that fails isn't retried on each launch. Run `cl update` to retry it.
3. It replaces the program you ran, and on Linux the per-user copy that
   `~/.local/bin/cl` and background hosting use, then opens the new version.
   On Windows the old `ord.exe` is renamed to `ord.exe.old` and deleted by a
   later update.
4. It runs the GStreamer, FFmpeg and Tailscale checks from `cl config --check`
   and prints only what needs attention. Run `cl config` to fix it.

Updates never restart hosting. On Linux the background host keeps running the
previous version until you click **Stop hosting**, then **Start hosting**. If
the launcher is already open, `cl` only brings it forward. Close it to update.
A build that ends while the launcher is open installs the next time you run
`cl`. A build with commits that aren't on `origin/master` is left alone.

In the launcher, **Check for updates** next to the version does the same
from the window. When `origin/master` has new commits, the button becomes
**Update to** the new commit. It builds in the background (cargo's progress
shows under **Activity**), installs, then restarts the launcher on the new
version. Sessions started from the launcher end when it restarts, so with a
session open it waits and shows **Restart to update** instead. Hosting
carries on. Unlike a plain `cl`, the button offers a commit that failed to
build before.

`cl update` checks, builds and installs without opening the launcher, and
works without a graphical session. Checks are skipped without a terminal,
for example when you double-click ORD, and with `cl --skip-checks` or
`ORD_SKIP_CHECKS=1`. Without a git clone, `git` or `cargo`, there is nothing
to update from. `cl update` says which one is missing. To reclaim the space,
delete `target/update` and run `git worktree prune`.

## Use

Only one launcher opens per login. Opening ORD again brings the open launcher
to the front.

Opening the launcher, including by double-clicking `ord` or `ord.exe`, also sets
up the `cl` terminal command for your account, so you can run `cl connect`,
`cl devices`, `cl send` and the other commands from a new terminal:

- **Linux** installs a per-user copy if there is none and links
  `~/.local/bin/cl` to it. Run `cl config` to update an existing copy.
- **Windows** writes `cl.cmd` next to `ord.exe` and adds that folder to your
  user Path. Keep `ord.exe` where it is, or open it again from its new folder.
  `cl` here is a `.cmd` file, so build tools that look for the Visual C++
  compiler (`cl.exe`) still find it. In a Visual Studio developer terminal the
  compiler comes first on the Path, so run `cl.cmd` there.
- **macOS** links `~/.local/bin/cl` to the program and adds `~/.local/bin` to
  your shell's login profile (`~/.zprofile` for zsh) if it isn't there.

A link or file at `~/.local/bin/cl` that belongs to another program is left
alone. The command used to be `ord`: the old `~/.local/bin/ord` link is removed
when it still points to ORD. The program file itself is still `ord`
(`ord.exe`).

Running `cl` from a terminal opens the launcher in the background and returns
the prompt, and the launcher keeps running after you close the terminal. Run
`cl gui --foreground` to keep it attached and print its log in the terminal.
Run `cl restart` from your desktop terminal to close and reopen the launcher,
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
  sign-in** switch. **Stop hosting** ends incoming desktop sessions and Videos
  for the current login. **Start hosting** resumes it. Closing the
  launcher leaves the background host running. **Pair phone** shows the QR code
  for [the phone app](#phones-and-tablets). The gear opens **Settings** for the
  host port, encoder, received files and diagnostics, and a link to this
  computer's Videos.
- **Connect** opens a desktop session. You can choose a decoder or turn on
  **View only**. **Connect over** picks **Auto** (the default: LAN when
  possible, otherwise Tailscale), **LAN only** or **Tailscale only**. The mouse
  starts uncaptured.
- **Videos** opens the selected device's [Videos](#videos) page in your
  browser. It works even while the device's desktop is in use.
- **Sending files.** Drop files on a session window to send them to the host,
  over the same LAN or Tailscale path as the session. Or drop files on the
  launcher, pick a hosting device, and click **Send** under **Send files**. That
  works even while the device's desktop is in use, and follows the **Connect
  over** choice (LAN when both devices share one, by default). **Choose…** next
  to **Save to** browses the host's folders so you can pick where the files go;
  **Default** goes back to the host's received-files folder. The launcher
  remembers the folder for each device.
- **Sessions** shows outgoing sessions, file transfers and desktop streaming
  stats. **Activity**, at the bottom, shows session logs.

Both ports default to 47820. Set the client remote port to match the host port.
The launcher refreshes devices every 15 seconds.

Run `cl host` to host in the foreground using the saved port and encoder. To
find a device and open a session, run these commands from the client.

```sh
cl devices
cl connect room-pc
cl connect room-pc --profile game
```

`cl config --check` shows the encoders and decoders found on this computer.

### Clipboard sync

In an interactive desktop session, copy text on either computer and paste it
on the other. Sync starts with the next copy after connecting and works over
both LAN and Tailscale when both ends support it. It shares plain text up to
63 KiB. View-only sessions and the phone web app keep their clipboards separate.

### File transfer

```sh
cl send room-pc report.pdf photos.zip
cl send room-pc --to ~/Documents/Work report.pdf
cl send room-pc --via lan --to "D:\Backups" disk.img
```

`--to` names a folder on the host. It must already exist. `~` and relative
paths start at the host's home folder. `--via` works like it does for `cl
connect`: `auto` (the default) sends over your LAN when both computers share
one and falls back to Tailscale, `lan` fails instead of using Tailscale, and
`tailscale` never uses the LAN. LAN transfers pair over Tailscale first, the
same way LAN desktop sessions do, so only your own devices can send.

The host saves received files in its Downloads folder (`XDG_DOWNLOAD_DIR` on
Linux). To choose another folder, open **Settings → Received files** in
the host's launcher, enter an absolute path and click **Use folder**. **Use
Downloads** switches back. The change applies to the next file, without
restarting the host. If the chosen folder goes missing (for example, an
unplugged drive), transfers fail instead of recreating it. Without `--to` (or a
folder chosen in the launcher), files go to this folder. It never replaces an existing file: a second `report.pdf` is saved as
`report (1).pdf`. Characters that aren't valid in file names on Windows are
replaced with `_`. A transfer that stops part-way leaves nothing behind.
Folders can't be sent yet, so archive them first. Files go one way, from the
viewer to the host. Files are accepted only from your own Tailscale devices,
the same as desktop sessions.

| Shortcut | Action |
| --- | --- |
| Ctrl+Alt+G | Capture or release the mouse |
| Ctrl+Alt+F | Fullscreen |
| Ctrl+Alt+M | Mute or unmute the host's sound |
| Ctrl+Alt+Q | Disconnect |

The launcher also shows a **Mute** button beside **Disconnect** while a
session plays the host's sound. Muting only silences this computer; the host
keeps playing. The window title shows "muted" while it is on.

The client prints frame rate, bitrate, round-trip time and frame jitter every
five seconds, and warns if Tailscale is relaying traffic instead of connecting
directly (relayed traffic adds delay, which matters most for gaming).

Both `--profile work` and `--profile game` select the same preset. It captures
at up to 60 fps, targets 30 Mbit/s for H.264 and 128 kbit/s for Opus, drops
frames older than 80 ms before sending, and plays immediately on the client.

Options: `--port` on every command, `cl host --encoder x264enc` and
`cl connect --decoder avdec_h264` to force an element, `cl connect --view-only`
to watch without sending input. `RUST_LOG=ord=debug` shows more detail.

## Coding agents

`cl mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server
on stdin and stdout. Claude Code and Codex both run it, so an agent can work
with your devices for you:

| Tool | What it does |
| --- | --- |
| `list_devices` | Lists your devices, as `cl devices` does |
| `send_files` | Sends files to a device, as `cl send` does, with optional `to` and `via` |
| `start_session` | Opens a desktop session window on this computer, as `cl connect` does, and waits until it connects. You control the session. The agent can't see the remote screen |
| `open_launcher` | Opens the ORD window, or brings it to the front |

`cl config` registers the server under the name `ord` for each agent it finds,
pointing at the installed program (Linux) or `ord.exe` (Windows):

- Claude Code: `claude mcp add --scope user ord -- <program> mcp`, which writes
  `~/.claude.json`.
- Codex: an `[mcp_servers.ord]` table in `~/.codex/config.toml` (or
  `$CODEX_HOME/config.toml`), with `tool_timeout_sec = 600` so that large
  files have time to send. The rest of the file is kept.

An existing server named `ord` that doesn't run ORD is left alone. To register
by hand, or with another MCP client, run `cl mcp` (or the full path to `ord`
followed by `mcp`) as a stdio server. Restart the agent after registering.
The tools reach other devices over Tailscale (or the LAN after Tailscale
pairing), the same as the terminal commands, so hosts still accept only your
own devices. A session started by an agent logs to
`agent-session-<device>.log` in ORD's data directory.

## LAN sessions

A desktop session pairs over Tailscale, then streams over the LAN when the host
has an address on the same subnet as the viewer. This skips Tailscale's
WireGuard tunnel and its smaller packets (the session stays encrypted by QUIC),
and works on home Wi-Fi, a wired network, or a
direct Ethernet cable between the two computers (their automatic `169.254.x.x`
addresses count as a LAN).

```sh
cl connect room-pc                 # LAN if possible, otherwise Tailscale
cl connect room-pc --via lan       # LAN or fail
cl connect room-pc --via tailscale # Tailscale only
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
from the LAN. On Windows, run `cl config` again to update ORD's rule. With ufw
on Linux, allow the port from your LAN, for example
`sudo ufw allow from 192.168.1.0/24 to any port 47820 proto udp`.

## Phones and tablets

There is no ORD app for Android, iPhone or iPad, and phones and tablets can't
host. Instead, each host serves a small web app that you open in Chrome on the
phone or tablet.

1. Install Tailscale on the phone, sign in with the same account as your
   computers and connect.
2. On the computer you want to use, open the launcher and click **This
   computer → Pair a phone or tablet**.
3. Scan the QR code with the phone's camera and open the link. Or click **Copy
   link** under the code and send the link to the phone.
4. The first time, the phone warns that the connection isn't private. Tap
   **Show Details**, then **visit this website** (in Chrome: **Advanced**, then
   **Proceed**).
5. Add ORD to the Home screen: **Share → Add to Home Screen** on iPhone and
   iPad, or **Add to Home screen** in Chrome's menu. ORD then opens full screen,
   like an app. The Home Screen app shows the warning once more the first time
   you open it.

The QR code holds the **direct link**, the computer's Tailscale IP address (for
example `https://100.86.235.83:47820/`). It works with **Use Tailscale DNS**
off on the phone. Let's Encrypt
can't certify a 100.x address, so the direct link uses a certificate the
computer makes itself, and that's why the phone warns. The warning doesn't
weaken anything: Tailscale already encrypts the connection, and the computer
only answers your own Tailscale devices. The certificate is kept, so the
warning doesn't come back when the host restarts. It changes only when the
computer's Tailscale address changes, or once a year.

When MagicDNS works on the phone, the pairing window's **MagicDNS link** tab
gives the computer's Tailscale name instead (for example
`https://room-pc.tail1234.ts.net:47820/`). It has a real certificate, so there
is no warning, but the phone's Tailscale app needs **Use Tailscale DNS** on.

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
mode, extra keys, fit or fill the screen, Ctrl+Alt+Del, full screen, gesture
help, view only and disconnect. **Fill screen** zooms until the desktop covers
the whole screen, with no black bars. Pinch to zoom further, and **Fit screen**
to see all of it again.

Turn the phone or tablet sideways during a session to go full screen. Chrome
on Android and iPad enter full screen at your next tap, and turning back
leaves it. iPhone Safari doesn't let pages go full screen, so on an iPhone add
ORD to the Home screen: that app always runs full screen.

Swipe up with three fingers to open the keyboard, and down to close it. The extra keys bar adds Esc, Tab, arrows, Home/End, Page Up/Down,
Delete, Print Screen and F1–F12. Tap Ctrl, Alt, Shift or ⊞ once to apply it to
the next key or click, or twice to keep it on. Hold an extra key to repeat it.
A hardware keyboard or mouse connected to a tablet works too.

The screen stays on during a session. Leaving Chrome releases any held keys,
and the session ends after two minutes in the background. A dropped connection
reconnects up to three times. The phone app streams at 12 Mbit/s with sound.
Turn off sound, turn on view only or show connection stats on the device list
page. The Android back button closes the menu, then disconnects.

**Requirements.**

- Use a recent Safari or Chrome. On iPhone and iPad, iOS 16.4 or newer decodes
  the video; sound needs a newer iOS release.
- The page needs HTTPS (an `http://` link can't decode video), so there is no
  plain HTTP link.
- For the MagicDNS link only: turn on **MagicDNS** and **HTTPS Certificates** on
  the DNS page of the Tailscale admin console, and on Linux let your user ask
  Tailscale for certificates with `sudo tailscale set --operator=$USER`.
  Certificates from Let's Encrypt are published in public Certificate
  Transparency logs, so the host's MagicDNS name (such as
  `room-pc.tail1234.ts.net`) becomes public. Its addresses and services stay
  private to your tailnet.

The host listens on TCP 47820 on its Tailscale address only, and answers to
both links there. Only untagged devices signed in as your Tailscale user get
past the TCP connection, the same check as desktop sessions, and the session
socket accepts only the page's own origin. The phone app takes the same single
session slot as a desktop client. The pairing window and `cl config --check`
show the links, or why phone access is unavailable. The certificates are kept
in ORD's data folder under `phone/`.

## Videos

Every host serves a movie and TV library at `/videos/` on the same HTTPS
addresses as the phone app, for example
`https://room-pc.tail1234.ts.net:47820/videos/`, or by Tailscale IP with the
same one-time warning. Open it from **Videos** in
the launcher, the Chrome extension or the phone app's device list, or type the
address into any browser on one of your Tailscale devices. It has the same
[requirements](#phones-and-tablets) as the phone app: MagicDNS and HTTPS
certificates turned on for your tailnet, and the same Tailscale identity
check. There are no accounts; your devices are the only way in.

- **Libraries** for movies and TV shows, built from folder and file names.
- **Plays files as they are when the browser can**, and converts them with
  FFmpeg as they stream when it can't (MKV, HEVC, 10-bit, AC3 and DTS audio,
  and so on).
- **Hardware conversion** with NVIDIA NVENC, Intel Quick Sync, VA-API, AMD AMF
  or Apple VideoToolbox.
- **Audio track switching and subtitles**: embedded tracks, `.srt`, `.ass` and
  `.vtt` files next to the video, and burned-in picture subtitles (PGS,
  VobSub).
- **Resume, Continue watching, Next up** and watched state.

Add a library under **Settings → Libraries** on the page. The folder picker
browses the host's disks (drive letters on Windows). Folders shared with the
old launcher Video list become a Movies library called "Videos" the first time
the host starts this version. Videos doesn't take the desktop session slot.

### Organising your files

The scanner reads folder and file names. This layout works best:

```
Movies/
  Heat (1995)/
    Heat (1995).mkv
    Heat (1995).en.srt          ← subtitle file, language from the name
    poster.jpg                  ← optional artwork
  The.Matrix.1999.1080p.BluRay.x264.mkv   ← release names are cleaned up

Shows/
  Severance/
    poster.jpg
    Season 1/
      Severance.S01E01.Good.News.About.Hell.mkv
      Severance - 1x02 - Half Loop.mkv
    Specials/
      Severance.S00E01.mkv
```

- Shows: the first folder under the library root is the show. `Season N` (or
  `S1`, `Series 1`, `Specials`) folders set the season when the file name
  doesn't. `S01E02`, `1x02` and leading episode numbers are recognised.
- Artwork: `poster.jpg`, `folder.jpg` or `cover.jpg` in the movie or show
  folder, or an image with the same name as the video. Without one, a frame
  from the video is used.
- Folders named `sample`, hidden folders and NAS system folders (`@eaDir`,
  `$RECYCLE.BIN`) are skipped.

Libraries rescan every 60 minutes by default, when the host starts, and when
you press **Scan**. If a library folder can't be reached (an unplugged drive or
an offline share), its items are kept rather than removed.

### How playback works

When you press play, the browser reports which codecs it can decode and the
host picks the lightest option:

1. **Direct play.** MP4 and WebM files the browser supports are sent untouched,
   with normal seeking.
2. **Repackaging.** The video is fine but the container or audio isn't (an
   H.264 MKV with AC3 audio, say). FFmpeg copies the video and converts only
   the audio, which barely uses the processor.
3. **Converting.** The video codec isn't supported, you picked a lower quality,
   or you're burning in picture subtitles. FFmpeg re-encodes to H.264, on the
   graphics card if one is chosen under **Settings → Conversion**.

Converted streams are fragmented MP4 sent as they're produced. Seeking within
what has arrived is instant; seeking further restarts FFmpeg at the new point.
The player shows which mode it's using in the bottom bar.

### Settings and data

Videos keeps its library database (`library.db`), cached thumbnails and
subtitles, and `config.json` in ORD's data folder under `videos/`
(`~/.local/share/open-remote-desktop/videos` on Linux). **Settings →
Conversion** on the page changes these:

| Key | Default | Meaning |
| --- | --- | --- |
| `ffmpegPath`, `ffprobePath` | empty | Full paths to the programs. Empty means the ones on PATH. |
| `hwAccel` | `none` | `none`, `nvenc`, `qsv`, `vaapi`, `amf` or `videotoolbox`. |
| `vaapiDevice` | `/dev/dri/renderD128` | VA-API render node (Linux). |
| `maxTranscodes` | `4` | Most streams converting at once. |
| `scanIntervalMinutes` | `60` | Automatic rescan interval. `0` turns it off. |

### Known limits

- No online metadata (posters, descriptions and cast from TMDB or TVDB).
  Titles come from file names.
- Safari and iOS are picky about streamed fragmented MP4, so converted streams
  may not play there.
- When the video is copied rather than re-encoded, a seek lands on the nearest
  keyframe at or before the point you picked.

## Chrome extension on Linux and Windows

The [Chrome extension](chrome-extension/) lists your Tailscale devices, opens
desktop sessions in the native ORD app and opens a device's
[Videos](#videos) in a new tab. Chrome and
ORD run on the client computer. Start ORD hosting on the remote computer and
sign in to Tailscale with the same user on both.

1. Set up ORD on the computer running Chrome. On Windows, double-click
   **Setup ORD.cmd**. On Linux, run `cl config`. Both register the companion
   Chrome uses to reach ORD. Administrator access is unnecessary.
2. On `chrome://extensions`, enable **Developer mode**, then click **Load
   unpacked** and select the `chrome-extension` folder. Windows setup opens
   this page the first time.
3. Open **Open Remote Desktop** from Chrome's Extensions menu. Choose
   **Connect** for a desktop session or **Video** to open the device's Videos
   page. Use **View only** to watch a desktop without sending
   keyboard or mouse input. Set **Remote port** to match the host.

The extension talks to ORD through Chrome's native messaging API. It requests
native messaging and local storage permissions. Chrome stores the remote port
and view-only setting locally. Device status in the popup comes from Tailscale.

Keep the ORD executable and extension folder in place after setup. If you
move either one, set up ORD again or load the extension from its new location,
respectively.

On Linux, if Chrome uses a custom user data directory, pass
`cl config --chrome-user-data-dir /path/to/user-data`. Find it in
`chrome://version` as the parent directory of **Profile Path**. To remove the
companion, run `cl uninstall` (with the same directory option, if you set one)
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

The background desktop host uses a signed-in X11 desktop session. Install
FFmpeg with the `libx264` encoder on the host for Videos. FFmpeg 8 works with
this setup. NVIDIA hardware encoding comes from `gstreamer1.0-plugins-bad` with the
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

`cargo test videos::tests` runs Videos end to end against generated clips:
scanning, browsing, direct play with ranges, playback plans, streamed
conversion, subtitles, thumbnails and watch progress. It skips itself when
FFmpeg isn't installed.

To exercise desktop sessions end to end, start hosting on a second computer
with an X11 desktop, then run:

```sh
ORD_SMOKE_ADDR=100.x.y.z:47820 cargo test desktop_sessions -- --ignored
```

Run `desktop_unavailable` as the test filter against a host without an
accessible X11 display to check that it refuses desktop requests.
