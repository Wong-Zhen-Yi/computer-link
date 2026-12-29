# Computer Link Reference Manual

Detailed CLI, setup, LAN, file transfer, coding agent, and build/test reference. For the overview, feature matrix, and quick start, see [README.md](../README.md).

## Set up

`cl config` checks everything Computer Link needs on a computer and sets up what is
missing. Run it after building, after updating Computer Link, or whenever something stops
working. It reports each item as `ok`, `warn` (an optional feature is missing)
or `FAIL` (Computer Link needs it).

| Check | What `cl config` does |
| --- | --- |
| GStreamer plugins for hosting and viewing | Installs missing plugins with Homebrew (`brew install gstreamer`) on macOS, `apt-get` on Debian and Ubuntu, or `winget` on Windows |
| Tailscale | Installs it (Homebrew cask on macOS, official script on Linux), starts its service/app, signs in and turns off Shields Up (`--shields-up=false`) so incoming connections are allowed |
| Permissions (macOS) | Checks Screen Recording and Accessibility permissions and offers to open the System Settings privacy panes |
| Firewall | Reports macOS Application Firewall status; allows UDP 47820 for desktop sessions and file transfers and TCP 47820 for the phone power panel on Tailscale in ufw (Linux) and Windows Firewall. For direct LAN sessions on Linux, also allows UDP 47820 from each of this computer's LAN subnets that ufw doesn't let in yet (see [What the ufw check counts as allowed](#what-the-ufw-check-counts-as-allowed)) |
| Administrator windows (Windows) | Offers a small input helper so viewers can click and type in Task Manager, Windows Security prompts and other windows with administrator rights. See [Clicks that do nothing on a Windows host](#clicks-that-do-nothing-on-a-windows-host) |
| Computer Link install (macOS and Linux) | Installs a per-user copy, the `cl` terminal command and sign-in hosting (`LaunchAgent` on macOS, XDG autostart on Linux) |
| Background host (macOS, Linux and Windows) | Reports its state. After an update, offers to restart it on the new version |
| Phone power (macOS, Linux and Windows) | Registers a separate power service at sign-in (`LaunchAgent` on macOS, XDG autostart on Linux, Run key on Windows) and starts it |
| Background host (Windows) | Adds Computer Link to Task Manager's Startup apps (unless Host at sign-in is off), starts it and reports its state |
| Claude Code, Codex | Registers Computer Link's MCP server (`cl mcp`) with each coding agent that is installed. See [Coding agents](#coding-agents) |
| cl on Path (Windows) | Writes `cl.cmd` next to `computer-link.exe` and adds that folder to your user Path so `cl` works in a new terminal |
| GStreamer on Path (Windows) | Adds GStreamer to your Windows Path so shortcuts can start Computer Link |
| Game controllers | Checks `/dev/uinput` access on Linux (offers a udev rule and `modprobe uinput`) and usbip-win2 or ViGEmBus on Windows |
| Desktop session, kernel, encoders, decoders, LAN addresses | Reports what it finds |

Computer Link's own per-user files are set up without asking. Before any system change,
such as installing a package, `cl config` shows the command and asks first. Use
`cl config --yes` to skip the questions, or `cl config --check` to only report.
Without a terminal to answer in, it only reports system changes. `--keep-host`
leaves a running background host alone instead of offering to restart it.

### What setup changes on your computer

- **Autostart**: the background host at sign-in (XDG Autostart on Linux,
  Task Manager's Startup apps on Windows) and the phone power service.
- **`cl` on your PATH**: on Linux, a per-user copy of Computer Link in
  `~/.local/share/computer-link/bin` and the `cl` command at `~/.local/bin/cl`;
  on Windows, `cl.cmd` and a user Path entry; on macOS, `~/.local/bin/cl` and
  a line adding `~/.local/bin` to your login profile (`~/.zprofile` for zsh),
  added when the launcher opens.
- **MCP registrations**: Computer Link's MCP server in Claude Code and Codex,
  when they are installed.
- **Firewall rules**: ufw rules on Linux and a Windows Firewall rule, after
  asking.
- **Input helper (Windows)**: `computer-link-input.exe` in Program Files and the
  scheduled task **Computer Link Input**, after asking. `cl uninstall` offers to
  remove both.
- **Tailscale settings**: installing or starting Tailscale, signing in, and
  turning off Shields Up, after asking.

The launcher does the same from its window: the gear at the top right opens
**Setup and diagnostics…**, which runs `cl config --check` and shows each item
with its status. **Set up** runs `cl config --yes --keep-host`, so it never ends
a session. On Linux, system changes ask for your password in a Computer Link
window (as `sudo`'s askpass helper); on Windows they ask for administrator
permission. The dialog also has
**Uninstall…**, which runs `cl uninstall --yes` after you confirm.

Clicking the Tailscale pill in the top bar (or **Tailscale…** in the gear menu)
opens Tailscale configuration powered by the Tailscale CLI on Linux, Windows
and macOS. It shows live connection state, account, health warnings and whether
Shields Up is blocking incoming connections, with one-click **Configure for
Computer Link** (`tailscale set --shields-up=false` and `tailscale up`) plus
toggles for connecting, allowing incoming connections, MagicDNS
(`--accept-dns`), subnet routes (`--accept-routes`) and turning off an active
exit node. On Linux, changes run directly when your account is the Tailscale
operator and fall back to `sudo -A` with the password prompt otherwise.

**Linux X11** — After building, run `./target/release/computer-link config` from your X11
session. Open a new terminal and run `cl` to open the launcher. If the terminal
still cannot find it, run `~/.local/bin/cl` or add that directory to your
shell's `PATH`. In a terminal without a graphical session, `cl` shows the
available commands. `cl devices` and `cl config` work without a window.

The background host starts through XDG Autostart in an active X11 session.

Some screen lockers, such as light-locker with LightDM, lock the screen by
switching to a login screen on another virtual terminal, and the desktop behind
it stops drawing. When a desktop session starts on a desktop locked this way,
the host brings the desktop back on screen through logind, and it locks the
desktop again when the session ends. If the host dies mid-session, the
background host locks it as soon as it notices, and any host locks it when it
starts. Only a login or lock screen is moved aside: when another user's
session is in front, the host leaves it there. While the session runs, the
host's own monitor shows the unlocked desktop too. Screen previews don't
unlock it, so they show a black screen while it is locked.

On Windows, Computer Link hosts at sign-in from Task Manager's **Startup apps**, where it
is listed once as `computer-link`. It runs without a window and shows an icon in the
  notification area (the tray): hover for its status, double-click to open the
  launcher, or right-click for **Open Computer Link**, **Next monitor preset**
  (also **Ctrl+Shift+M**), **Monitor presets**, and **Stop hosting**. After resume
  from sleep, Choose Monitor can restore the last active preset. The same entry
starts the phone power service, so it stays listed while **Host at sign-in** is
off. Turning Computer Link off in Task Manager's Startup apps stops both starting at
sign-in; turning **Host at sign-in** back on in the launcher turns it on there
too. Startup runs `computer-link.exe`
from where it is, so keep it in place. The host's log is
`%APPDATA%\computer-link\data\host.log`.
Rerunning `cl config` keeps your saved port, encoder and startup preference.
Sign in to Tailscale with the same user on every device. `cl uninstall` stops
the installed host and removes the executable, startup entry, and Computer Link's MCP server from Claude Code and Codex. It keeps your
preferences. The background host log is in
`${XDG_DATA_HOME:-$HOME/.local/share}/computer-link/host.log`, and the phone
power service's log, which records why a phone couldn't open a desktop, is
`power-agent.log` next to it.

**Windows** — Double-click [**Setup Computer Link.cmd**](Setup%20Computer%20Link.cmd).
If `computer-link.exe` is next to it, setup uses that copy. Otherwise it builds
Computer Link from source: it installs Git, the Visual Studio C++ build tools,
Rust, GStreamer with its development files and pkg-config with `winget` when
they are missing, uses the git clone the setup file is in (or clones this
repository into `%USERPROFILE%\computer-link`), saves `PKG_CONFIG_PATH` for later
builds and runs `cargo build --release`. The first build can take half an hour.
A build from a git clone updates itself afterwards (see [Updates](#updates)).
If GStreamer is missing, Computer Link cannot start, so the setup
file offers to install it with `winget` first, then runs `cl config`. Install
and sign in to Tailscale on this computer. Windows asks for administrator
permission only to add the firewall rule. Setup adds the folder holding
`computer-link.exe` to your user Path, so open a new Command Prompt or PowerShell window
and run `cl` to open the launcher. Keep `computer-link.exe` in place after setup. If you
move it, run the setup file again. `.\computer-link.exe uninstall` removes
Computer Link's MCP server from Claude Code and Codex, and offers to
remove the firewall rule.

## Updates

When automatic updates are enabled, typing `cl` in a terminal checks for a
newer version before opening the launcher. Setup runs after an update is
installed and whenever you run `cl config`. If the open launcher is already
building an update, `cl` waits up to 10 minutes for it. When the launcher has
an active session, backup, or update build, `cl` asks before restarting it.
Declining brings the open window forward.

```
Checking for updates. To skip that, run `cl --skip-checks` or set COMPUTER_LINK_SKIP_CHECKS=1.
[ ok ] Update             up to date (8ec327c)
```

When `origin/main` is ahead, the same command builds and installs, then the new process prints `updated from …` and runs setup (`Setting up Computer Link on this computer.`). A launch that is already current stops after the `up to date` line and opens the launcher.

1. It fetches `main` from GitHub in the clone Computer Link was built from. Your
   clone gets nothing but the fetch. Its branch, files and uncommitted changes
   stay as they are.
2. When `origin/main` has commits that the running build doesn't, it builds
   that commit in a separate worktree, `target/update/src`, with its own build
   folder, `target/update/build`. It fetches only over authenticated
   transports (HTTPS or SSH, never `http://` or `git://`) and builds with
   `--locked`, so the dependency versions are the ones the commit pins.
   The `release-update` Cargo profile builds into `target/update/build/release-update`
   with incremental compilation and no debug info. The first build there
   compiles dependencies from scratch and takes several minutes. Later builds
   reuse compiled artifacts. A manual `cargo build --release` is also
   incremental, but still includes line numbers. Cargo output shows in the terminal. When an update is retried for the
   same commit, Cargo can reuse the build if its files are still current.
   If linking fails or the built program cannot confirm its commit, the
   updater clears Computer Link's own build files and tries once more. A build
   that fails isn't retried on each launch. Run `cl update` to retry it.
3. It replaces the program you ran, and on Linux the per-user copy that
   `~/.local/bin/cl` and background hosting use. On Windows the old `computer-link.exe`
   is renamed to `computer-link.exe.old` and deleted by a later update.
4. It runs `cl config` from the new program, so the setup that points at Computer Link
   (the `cl` command, the startup entry, the Claude Code
   and Codex MCP registrations, the Windows Path entry) follows the new
   version. It runs without asking anything: changes that need `sudo` or an
   administrator are only printed, and hosting isn't restarted by it.
5. After an install, the new process runs the same interactive setup as `cl config`. Setup asks before system changes. The non-interactive `cl config` from step 4 has already refreshed Computer Link's own files. A launch that is already current, ahead of GitHub, or unable to update does not run setup; run `cl config` yourself when you want that. The launcher opens or restarts even if setup reports a problem.

The launcher and the background host each notice when a new program is
installed over theirs, by an update or by `cl config`, and restart on it
after sessions and transfers finish. Builds with commits outside
`origin/main` are kept.

If automatic updates are enabled, the launcher keeps itself current without a click, because it's usually
opened without a terminal (sign-in or the tray), where
`cl`'s check doesn't run:

- It fetches GitHub when it opens, every 10 minutes after, and within a few
  seconds of the clone's copy of `origin/main` moving, as a `git push` or
  `git pull` in that clone does.
- A newer commit builds by itself once no other has followed it for 30 minutes,
  or once it is 4 hours ahead of the running build, at low priority so
  it doesn't take the CPU from a game. Cargo's progress shows under
  **Activity**. Then it installs, runs `cl config`, and restarts.
- A laptop on battery waits until it is plugged in, and asks your other
  computers not to update it until then. Clicking **Update to** or running
  `cl update` on it builds anyway. A laptop's background builds use half its
  cores.
- A commit that failed to build is built again only when you click, or once
  GitHub has a newer one.
- The launcher and the managed host wait for active sessions and transfers
  before restarting. The launcher preserves its minimized state.

**Check for updates** (the arrow-into-tray icon next to the version) checks
straight away. When
`origin/main` has new commits, the button becomes **Update to** the new
commit. A click builds now. The automatic path builds without a click when enabled. After an update
error, use the update control to retry or copy its details. `cl --version`
and the launcher show the source date and commit for builds from Git. Update
both computers together if a protocol change prevents them from connecting.

Every host reports its commit when the launcher asks whether it's hosting.
Each device in the sidebar shows that short commit next to its path, and the
selected device also shows it next to its address, in amber when it differs
from this computer's (**Older version** for a host from before hosts
reported it, shown only when this build knows its own commit). A different commit means one of the two computers is behind,
so the launcher checks GitHub right away instead of at its next scheduled
check. When this computer is behind, **Update to** appears and builds as
described above. The other computer's launcher does the same when it is the
one behind. `cl devices` lists each host's commit, and the MCP
`list_devices` tool reports it with this computer's.

`cl update` checks, builds and installs without opening the launcher, and
works without a graphical session. When this build already matches GitHub,
it prints the program path and stops; `cl update --force` rebuilds that same
commit and reinstalls it anyway (useful when the installed binary looks wrong
or another update left things half-applied). If another update still holds the
lock after ten minutes, `cl update` errors instead of exiting quietly.
Startup updates and setup are skipped without a terminal,
for example when you double-click Computer Link, and with `cl --skip-checks` or
`COMPUTER_LINK_SKIP_CHECKS=1`. Without a git clone, `git` or `cargo`, there is nothing
to update from. `cl update` says which one is missing. To reclaim the space,
delete `target/update` and run `git worktree prune`.

To update another computer, click the arrow-into-tray icon beside its status
dot in the device list. The host must be reachable over Tailscale and running
a version that supports remote updates. Update older hosts locally once to
enable the button. The target builds from its own Git checkout and reports the
result in **Activity**. The host shares a 30-minute budget between waiting
for another update, fetching, and building, including any build retry.
Per-user setup gets one more minute. The launcher stops waiting after 32 minutes.
Remote update requests require **Automatically check and install updates** on the host.
Setup runs `cl config --keep-host` without prompts. Run `cl config` locally
if the host log reports a setup warning or system changes are needed.
A managed host switches to the installed version after its active sessions
and transfers finish. If you started hosting with `cl host`, restart that
process to use the new version.

With automatic updates enabled, Computer Link can also update other devices
on your tailnet when a new commit reaches the remote default branch. The background host watches
the source checkout's remote branch and periodically fetches upstream. It uses
that same fetch for its own automatic update. When a
new commit has been the newest for 30 minutes (or a device comes online running an older commit), it sends
a remote update request over Tailscale to each capable host running a different
commit, and updates itself without waiting for a session to end. When background hosting is off, the open
launcher propagates new commits to your other online devices the same way.

## Use

Only one launcher opens per login. Opening Computer Link again brings the open launcher
to the front.

Opening the launcher, including by double-clicking `computer-link` or `computer-link.exe`, also sets
up the `cl` terminal command for your account, so you can run `cl connect`,
`cl devices`, `cl send` and the other commands from a new terminal:

- **Linux** installs a per-user copy if there is none and links
  `~/.local/bin/cl` to it. Run `cl config` to update an existing copy.
- **Windows** writes `cl.cmd` next to `computer-link.exe` and adds that folder to your
  user Path. Keep `computer-link.exe` where it is, or open it again from its new folder.
  `cl` here is a `.cmd` file, so build tools that look for the Visual C++
  compiler (`cl.exe`) still find it. In a Visual Studio developer terminal the
  compiler comes first on the Path, so run `cl.cmd` there.
- **macOS** links `~/.local/bin/cl` to the program and adds `~/.local/bin` to
  your shell's login profile (`~/.zprofile` for zsh) if it isn't there.

A link or file at `~/.local/bin/cl` that belongs to another program is left
alone. The program file itself is `computer-link` (`computer-link.exe`).

Running `cl` from a terminal opens the launcher in the background and returns
the prompt, and the launcher keeps running after you close the terminal. If
the launcher is already open, `cl` restarts it, asking first if a session,
backup or update build is running from it.
`cl gui` only opens it or brings the open one forward. Run
`cl gui --foreground` to keep it attached and print its log in the terminal.
Run `cl restart` from your desktop terminal, or choose **Restart Computer
Link** from the gear menu, to close and reopen the launcher, also detached from
the terminal. The menu item is unavailable while a session, backup or update
build is running from the window. Its log is in
`${XDG_DATA_HOME:-$HOME/.local/share}/computer-link/launcher.log` on Linux and
`%APPDATA%\computer-link\data\launcher.log` on Windows. The log appends across
starts and rotates to `launcher.log.1` past 1 MB, so a failed launch stays
available for analysis. Restarting the
launcher ends outgoing sessions opened from that window. Background hosting
continues.

The launcher lists your computers on the left. Pick one, and the rest of the
window acts on it.

- **The device list** groups your computers by hosting status, marks relayed
  Tailscale paths and says when an offline computer was last seen. Filter by
  name or address with **Ctrl+K**. **Up** and **Down** move through the list,
  and **Enter** in the filter selects the first match, then connects to it
  once it is ready. Click **Clear filter** beside the query or press **Escape**
  while the filter has focus to clear it. To open an unlisted computer, type its
  Tailscale name or IP below the list and click **Open**. In a narrow window,
  the list becomes a filter box and **Device** menu at the top (Ctrl+K still
  focuses the filter), and **This computer** (address field and hosting
  controls) sits under an open heading below it.
- **This computer**, below the list, shows host status and the **Host at
  sign-in** switch. **Stop hosting** ends incoming desktop sessions and file
  transfers for the current login. **Start hosting** resumes it. Closing the
  launcher leaves the background host running. The gear opens **Host
  settings** for the host port, encoder, received files and diagnostics
  (Escape closes it). The port and encoder can only change while hosting is
  stopped.
- **Connect** opens a desktop session in its own window. When this launcher
  already has a live desktop on the selected computer, the primary button
  becomes **Show** and focuses that session window instead of starting another.
  While another computer is in a session there, it becomes **Take over**. To
  connect to more than one PC, return to the launcher, select another computer,
  and click **Connect** again. **Sessions** also has **Show** for each outgoing
  desktop. Use **Disconnect** to end the session on that desktop. You can turn
  on **View only**, and **Connect over** picks **Auto** (the default: LAN when
  possible, otherwise Tailscale), **LAN only** or **Tailscale only**. **FPS**
  (`Auto`, `60`, or `120`) is saved per device; during a live session the row
  shows the effective fps the host is streaming. **Advanced** holds the remote
  port and decoder, and its heading names either one when it isn't the default.
  Work sessions open windowed with the mouse uncaptured; Game sessions open in
  borderless fullscreen (with a **Fullscreen** switch in the launcher) and
  capture the mouse for relative 3D aiming while the host hides its pointer. When the host reports
  more than one monitor, **Monitor** lists them and is saved per device.
  **All displays** (Linux) captures the whole desktop. Choosing a monitor
  captures only that screen, and the screen preview follows it. Hover
  **Connect** for the session window's shortcuts. The **Sessions** heading's
  info icon lists them too, while a desktop session is open.
- **Hardware.** On a wide window the right side is a dashboard for the
  selected computer while it is hosting, including during a desktop session.
  CPU, memory, disks, network, temperatures, and power still update about
  every two seconds. GPU details and the Activity list update about every
  ten seconds while a session is running, so NVML and a process
  walk do not land on every sample. It shows CPU
  usage, clock, load and temperature; each GPU's usage, temperature, memory
  and power; memory; disk space and, where the drive reports it, temperature;
  throughput of the physical Ethernet and Wi-Fi adapters; and power. Power is
  a best-guess whole-PC wall draw: battery discharge while unplugged,
  otherwise the platform or CPU/memory/GPU sensors plus an allowance for
  drives, fans, the board and typical PSU loss, labelled as an estimate.
  Under the watts it shows a rough $/hour at $0.15/kWh. Under that,
  **Activity** lists the processes using the most CPU or memory, with each
  row showing memory size and a labelled CPU share (for example `12% CPU`).
  **Stop** asks that computer to end one, after a confirmation. It will not
  stop Computer Link itself, and a process that has already exited is left
  alone. The readings above that list stay in place, and only the list
  scrolls. A short column cuts off the lower readings so the list stays on
  screen. Anything the dashboard can't measure is left out or shown as a
  dash. Hover a shortened disk path to read the full mount.
  Older hosts that only report CPU and GPU still show those. Drag the column's
  left edge to resize it. A window too narrow to keep 360 points for the
  screen, or one where the device sidebar has folded away, leaves the column
  out.
- **Terminal.** **Terminal**, next to **Files**, opens an interactive shell for
  the selected computer across the workspace. It works for this computer (local
  shell), manual addresses, and any online, hosting, or LAN-paired computer. The
  hardware column stays where it is, and **Close** returns to the computers. The
  launcher remembers whether the terminal was open. For remote computers running
  Computer Link host, Terminal connects directly over Computer Link's
  authenticated connection (Tailscale or saved LAN route) — no SSH server,
  password, or host-key prompt is needed on Windows, Linux, or macOS. If the
  remote computer is not hosting Computer Link (or runs an older version),
  Terminal automatically falls back to OpenSSH (`ssh`), using the local OpenSSH
  configuration and optional **SSH user** field saved per computer. An open
  shell stays on the computer named in the terminal while you close it or select
  another device. Use **Disconnect** to end the shell, **Clear** to remove the
  output after it exits, or **Reconnect** (or Enter in the finished terminal) to
  try again. In a narrow window, the terminal fills the workspace. Ctrl+= and
  Ctrl+- change the terminal's font size and Ctrl+0 resets it. The shell always
  gets the terminal's current size (shown as columns×rows above the output), so
  full-screen programs fit the window exactly, and closing the terminal doesn't
  resize it.
- **CPU and GPU.** Those readings live in the **Hardware** column for the
  selected computer. A temperature turns amber when it runs hot (85 °C for the
  CPU, 83 °C for the GPU). Linux hosts report CPU usage and temperature (Intel
  `coretemp`, AMD `k10temp`, or a board thermal zone), and AMD GPUs through
  `amdgpu`. macOS hosts report CPU and GPU usage and temperature,
  the CPU clock, the internal disk's temperature, fans, and the whole computer's
  power as its battery system measures it. Windows hosts report CPU usage and
  clock, the ACPI thermal zone as the CPU temperature, drive temperatures, every
  GPU's usage and memory, and power from the battery or the CPU's energy meter.
  Some hardware doesn't offer all of these: Intel graphics on Windows has no
  temperature, and motherboard CPU/case fans require no third-party monitoring
  apps — Linux uses its built-in `hwmon` driver (`cl config` can load the
  board's Super I/O module, install the udev rule, or install `nct6687d` when
  the in-tree `nct6683` driver exposes read-only PWM) with a built-in Super I/O
  fallback over `/dev/port`, macOS reads and controls Apple SMC directly, and
  Windows reads NVIDIA GPU fans (`nvml.dll`), ASUS motherboard CPU/case fans
  via built-in ACPI WMI (`ASUSHW`, when run as administrator), other GPU fans
  (`D3DKMT`), and ACPI `Win32_Fan` directly. CPU and GPU fan sliders appear
  inline on their rows in the **Hardware** column, and case fans appear in
  **Case Fans** below **Activity**. None of the standard readings need
  administrator rights.
  NVIDIA GPUs are read through NVML on Linux and Windows.
- **Take over and Disconnect.** One computer at a time uses a host's desktop.
  While another computer is in a session there, the primary button becomes
  **Take over**: connecting ends that session, and its window closes saying
  which computer took over. `cl connect` does the same. **Disconnect**, next to
  that button, ends the session on the selected desktop without starting one:
  this computer's own session there, or otherwise whichever computer is in it
  (over Tailscale; its window closes saying which computer disconnected it).
- **Wake.** When the selected computer is offline and its Wake-on-LAN MAC
  address is saved under **Power…**, **Wake** takes the place of **Connect**.
- **Screen.** Under the connection controls, the launcher shows the selected
  device's screen card. Use **Preview** | **Choose Monitor** to switch what
  fills that card. **Preview** is a view-only picture while the device is
  hosting, refreshed once a second. The host sends a sharp JPEG, at most 2560
  pixels wide, and only when the screen changed, so a still screen costs almost
  nothing. When the host can't capture its screen, as when it is locked or off,
  it stops trying for up to a minute at a time. It follows **Connect over** and works while someone else is using
  that desktop. Double-click it to connect. The picture stops while the
  launcher is minimized, and while **Choose Monitor** is selected. **Choose
  Monitor** shows that computer's display layout in the same space: **click a
  display** to choose which screen Connect and Preview capture (same as the
  **Monitor** menu in the connection controls), or **drag** a display on a
  Windows or Linux host to rearrange the desktop without changing resolution or
  refresh. An outline shows where it will land, and Esc cancels the drag. This machine appears in the device list under **READY** (when
  hosting) like any other computer—select it, then **Choose Monitor**, to
  arrange its displays locally (also works when Tailscale cannot probe peers;
  opening **Choose Monitor** with nothing selected picks this PC). It also
  shows Monitor Chooser chrome—per-display on/off, resolution and refresh rate,
  presets with Save / Next, Identify, Refresh, Open display settings, and
  Keep/Undo countdown controls—locally for this computer, or over Tailscale for
  another host (`cl monitors status|refresh|identify|keep|revert`).
  On every host, Choose Monitor lists the layout, lets you pick capture, Identify
  highlights in the launcher, and **Open display settings** opens that OS's display
  panel (Windows, Linux, or macOS). On Windows (CCD) and Linux (RandR) hosts,
  Choose Monitor also applies enable/disable, drag-to-arrange positions, resolution,
  refresh rate, and presets with the same 15s Keep/Undo and 5s preset countdowns as
  Monitor Chooser. Windows adds tray presets, Ctrl+Shift+M, Identify overlays, and
  wake restore. The order you keep is saved: a display turned off and on again
  returns to its place, and each preset keeps its own order. A preset saved by an
  older version has none until you save it again. On Linux, the order is also put
  back when you sign in, which needs **Host at sign-in** and replaces an order
  set in the desktop's own display settings. macOS hosts stay read-only for those apply actions and show a short
  note. A Windows probe lists the same active monitors Choose Monitor arranges.
  To use a computer with no monitor, plug in an HDMI or DisplayPort dummy plug.
  Without a picture to show, the card shrinks to a note saying why, such as the
  device being offline or not hosting. If the preview itself fails, that note
  wraps the reason and says it is trying again.
- **File transfers.** Click **File transfers** in the device toolbar to open the
  two-pane file browser (the sole file-transfer interface). Each computer has its
  own folder history, Up button, shortcuts, a dedicated **Drives** bar that
  auto-refreshes when volumes are mounted or unmounted (with an active drive
  badge in the pane header), and clickable path. Double-click a folder to open
  it, or use the checkboxes to select several files and folders. Sort by
  clicking a column header or using **Sort** when some columns are hidden. The
  panes stack in narrow windows. **Send** and **Get** (or dragging files and
  folders directly from one pane onto the other pane or onto a subfolder, or
  dropping files from your OS file manager onto the window) copy into the target
  folder, skipping already-identical files and replacing differing copies in
  place (`--replace`) so both folders converge to a 100% match. Press Esc to
  cancel an in-flight drag. Click **Sync** in the header to merge both folders
  right away (keeping all files from both sides, matching by relative path and
  byte size in a single pass with no hashing or post-sync verify pass). Numbered
  files like `IMG (1).jpg` count as ordinary files, and Computer Link remembers
  each folder pair's common files so single-sided edits resolve accurately even
  when device clocks disagree. While a sync runs, click **Hide** to move around
  the app (a clickable **Syncing …%** pill stays visible in the header) or
  **Cancel sync** to stop after the current file finishes (half-copied files
  resume next time). Open **More…** next to **Sync** for **Keep all files**,
  one-way **Mirror** (deletes destination-only extras), or **Deep verify
  (SHA-256)** to hash every same-sized file on both sides. **Transfer activity**
  shows the source path, destination, bytes copied, and speed. A download
  that wasn't aimed at a chosen folder names this computer's received-files
  folder, and **Show** on a finished download opens it. Folder transfers
  show the current file, the number of files confirmed in the current pass, and
  the estimated time left across that pass once enough data has moved.
- **Sessions** lists outgoing desktop sessions in the left column, under the
  device list and above **This computer**, so they stay on screen while the
  screen preview fills the middle. Each row shows the computer, the mode and
  the route. **Show** focuses that session's window, **Mute** toggles its
  sound, and **Disconnect** ends it. Hover a row for the stream numbers. In a
  narrow window the column folds away and **Sessions** sits below the screen.
  **Activity**, at the bottom, shows session logs. Its one-line summary leaves
  out the causes of an error; expand it or hover the line for the full text.
- **The header** shows the product name and version, Tailscale status,
  **Refresh**, **Check for updates**, and the gear for host settings. Link
  rates and CPU/GPU meters live in the **Hardware** column for the selected
  computer, not in the header.

Both ports default to 47820. Set the client remote port to match the host port.
The launcher refreshes devices every 15 seconds.

Run `cl host` to host in the foreground using the saved port and encoder. On
macOS, which has no background host, **Start hosting** in the launcher runs it
while the window is open. To
find a device and open a session, run these commands from the client.

```sh
cl devices
cl connect room-pc
cl connect room-pc --profile game
cl connect room-pc --monitor 1
```

`--monitor` is the monitor's index from the host, starting at 0. Leave it out
to capture the whole desktop on Linux, or the host's default monitor on
Windows and macOS.

`cl devices --json` prints the list as JSON, for scripts. To run one command on
another computer over SSH:

```sh
cl run room-pc hostname
cl run --user sam room-pc "dir /b"
cl run --shell powershell room-pc 'Get-Process | Sort-Object CPU | Select-Object -Last 5'
cl run --script ./check.ps1 room-pc
```

Options go before the computer's name; everything after it is the command, in
that computer's shell syntax. With `--shell powershell` the quotes, pipes and
`$variables` in it arrive unchanged; put it in single quotes so your own shell
leaves them alone. `--script` runs a `.ps1`, `.sh` or `.bash` file from this
computer there, and `--cwd` sets the folder. `cl run` ends with the command's
exit code.
Without `--user` it signs in with the user name saved in the launcher's
Terminal, or else your SSH configuration. It needs the same SSH setup as the
Terminal.

### Reach a computer that stopped answering

A computer with little memory left can take minutes to answer.
`cl recover` waits for it and reports what is using its resources.
Pausing Computer Link's update build can reduce CPU load. A paused
process still holds its memory.

```sh
cl recover diagnose box
cl recover diagnose --banner-timeout 60 --total-timeout 600 --background box
cl recover status <job-id>
cl recover relieve --resume-after 180 box
cl recover resume box
```

- `cl recover diagnose` changes nothing on the other computer. It tries the
  direct cable, then other LAN addresses, then Tailscale. It makes one
  connection at a time, because several at once add load to a computer that is
  already short of memory. Each route waits up to `--banner-timeout` (15 s, at
  most 120) for the SSH server to answer. While some route accepts the
  connection without answering, it pauses 5 s and goes round again, until
  `--total-timeout` (60 s, at most 900). The report distinguishes these states.

  | State | Meaning |
  | --- | --- |
  | `working` | Signed in and ran the checks |
  | `accepting_tcp_no_answer` | TCP connected but the SSH server did not answer in time. The computer may be overloaded |
  | `login_refused` | SSH answered but refused the login or the host key |
  | `unreachable` | Nothing accepted the connection |
  | `not_tried` | An earlier route worked or the wait ended before this attempt |

  Once in, a single SSH session reports load (CPU use on Windows), available
  memory, swap, memory pressure, the largest processes, the builds running
  and recent out-of-memory kills where available. It works for Linux, macOS and Windows
  computers. `--background` starts the wait as a job and prints its ID at
  once. `cl recover status <job-id>` shows the result. A job whose process
  ended without a result shows as `abandoned`. Job records are kept for a day.
- `cl recover relieve` pauses only the Computer Link updater's build. On Linux
  and macOS, it checks the build's parent process and update directory before
  pausing its build tools. On Windows, an updated Computer Link waits before
  starting new compilers and lets active compilers finish. Windows builds
  with a custom compiler, a compiler wrapper or included Cargo configuration
  skip this feature. The update deadline still applies during a pause.
  The destination resumes automatically after `--resume-after` seconds
  (default 180, range 10–900), even if you disconnect.
- `cl recover resume` resumes that paused build early.

It uses the same SSH setup and strict host key checking as `cl run`.

`cl config --check` shows the encoders and decoders found on this computer.

### Power controls

Select a computer and open **Power…** in the launcher. **Sleep**, **Restart**
and **Shut down** ask for confirmation and need Computer Link hosting or its phone
power service running on the target, on systemd-based Linux or Windows. They
are available while the target is online. The host uses its signed-in
account’s power permissions. Save any open work before restarting or shutting
it down. Restart requires a version of Computer Link that supports it on the target.

For **Wake**, enable Wake-on-LAN in the target computer’s firmware and network
adapter settings, then enter its wired adapter’s MAC address (as
`00:11:22:33:44:55`, `00-11-22-33-44-55`, `0011.2233.4455` or
`001122334455`). Leave **Send from** on **This computer** if this computer is
on the target’s LAN. From elsewhere, pick an online computer on that LAN that
runs Computer Link, and set its port if it isn't the default. The launcher
remembers these settings for each target, and once they are saved, **Wake**
replaces **Connect** while the target is offline.

After a request, the dialog watches the device list: it says when a woken
computer comes online (or what to check if it hasn't after three minutes), and
when a computer that was asked to sleep or shut down goes offline. A host that
goes to sleep before it replies counts as asleep once it shows as offline.
For Restart, the dialog reports whether the request was acknowledged.
Waking from a full shutdown depends on the target’s hardware and OS settings.
After a cold boot, hosting at sign-in starts when you sign in to the desktop.

```sh
cl power sleep room-pc
cl power restart room-pc
cl power wake 00:11:22:33:44:55
cl power wake 00:11:22:33:44:55 --via always-on-pc
cl power shutdown room-pc
```

### Monitors

List connected monitors on this computer or a hosting device (indexes match
`cl connect --monitor` / MCP `start_session`'s `monitor` argument). Arrange
Choose Monitor topology with `status` / `refresh` / `identify` / `keep` / `revert`:

```sh
cl monitors list
cl monitors list room-pc
cl monitors list room-pc --json
cl monitors status room-pc
cl monitors refresh room-pc
cl monitors identify room-pc
```

### Phone power controls

1. Connect the phone to Tailscale using the same account as your computers.
2. On the Computer Link computer that will serve the panel, run `cl config` to set up
   the phone power service. In the launcher, open **This computer → Phone panel**
   and start phone power if prompted.
3. Scan the QR code or use **Copy link** and open the link on your phone.
   The HTTP link uses the computer’s Tailscale IPv4 address, so MagicDNS and
   Tailscale DNS can be off. Tailscale’s WireGuard tunnel encrypts the traffic,
   and whois on the connection is the access check (same account, untagged device).
4. Each computer has its own page. Swipe sideways, or tap a name at the top, to
   change computer. Use the top bar buttons to **search/filter** computers (or
   open a computer manually by Tailscale name/IP), **refresh** the list, or view
   the **activity log**. Each card shows connection status, Tailscale path
   (Direct or Relay), build commit badge, live screen previews (toggleable 2s
   refresh), hardware summary, **Disconnect** (when in use), **Start/Stop hosting**,
   and quick tools: **Files** (upload, browse/download, received files, 1-to-1
   folder sync, and scheduled backups), **Terminal** (SSH shell), **Monitors**
   (Choose Monitor display topology), **Activity** (full hardware dashboard +
   stop remote processes), **Agents** (MCP activity), **Clipboard**, and active
   **Browser sessions**. Use Wake, Sleep, Restart or Shut down as needed (the
   panel watches for the computer to come online or go offline). **Settings**
   holds the Wake-on-LAN MAC address and Computer Link port. A desktop in use
   shows its screens without pictures.
   In **Files**, an upload continues to the original computer if you close
   the sheet. Reopen **Files** to see progress or cancel. Opening **Files**
   on a different computer clears staged files, folder paths and sync options.
   Any phone on your Tailscale account can open the panel. It is
   reachable only from this computer's Tailscale address, not from the LAN or
   the public internet.

For Sleep, Restart and Shut down, set up the power service with `cl config` on each
target. It runs independently of desktop hosting. **Stop hosting** and
**Host at sign-in** control desktop hosting and file transfers. To run the
power service in the foreground, use `cl power-agent`. If the target uses
a custom Computer Link port, enter it under **Settings** on its page. If upgrading from
a build that served the phone panel through the desktop host, restart that
old host once to release the TCP port.

For Wake, open the panel on a second Computer Link computer that stays awake on the target’s LAN.
Enter the target’s wired adapter MAC address under **Settings** on its page.
That relay sends the Wake-on-LAN packet, including when the phone is away from
home. The relay's panel goes offline when the relay sleeps, restarts or shuts down.
Run `cl config` on the relay if its firewall blocks TCP access to the host port.


### Desktop on a phone or tablet

Choose a computer in the phone panel and tap **Connect**, or tap the screen you
want. The desktop opens in the browser: no app, certificate or pairing.
Connecting takes over from whoever is using that computer's desktop, as it does
from another computer.

If the picture freezes, the browser asks the host for a fresh frame. If the
picture stays frozen or the connection drops, it makes a few reconnect attempts
while the page is visible. Use **Reconnect** to try again after those attempts
run out. If another viewer takes over, the desktop shows who ended the session
when the host provides a name. Use **Play video** if the browser requires a tap
before it can show the picture.

The picture fills the screen, and the whole picture works as a trackpad:

- Drag one finger to move the pointer and tap to click. Tap, then touch again
  and drag, to drag something.
- Tap with two fingers to right-click, or three to middle-click. Drag two
  fingers to scroll and pinch to zoom.
- An Apple Pencil clicks and drags where it touches, so you can draw.
- **Keyboard** opens the device's own keyboard, with a row of the keys it lacks
  above it. Tap **Ctrl**, **Alt**, **Shift** or **Win** once for the next key,
  or twice to hold it.
- **⋯ (Session)** holds Mode (`Work` / `Game`), Frame rate (`Auto` / `60` / `120`),
  **View only**, **Sound** mute, **Picture** controls (Contrast & Color, Subtle/Strong),
  Controller status (via the browser Gamepad API when available), **Clipboard**
  (receive copies from the computer, copy to device, send to computer clipboard,
  or type text), **Send files**, Shortcuts, Touch gestures, Connection stats, and
  **Disconnect**.
- In **View only**, tap the **View only** button in the session bar to return
  to the options and enable input again. Changing this setting reconnects.
- Add the panel to the Home Screen to use it without the browser's bars.

### Clipboard sync

While hosting, Computer Link keeps plain-text copies (up to 63 KiB) synced in
the background across all of your online hosting devices, even when the launcher
window is closed. Background sync checks the clipboard about once a second.
Local copies are pushed over Tailscale (or saved LAN pairings when Tailscale is
unavailable), and copies received from another device are fingerprinted so they
are never relayed back in a loop. You can turn background clipboard sync off per
computer under **Settings → Sync clipboard across devices**.

During an interactive desktop session, clipboard sync also runs directly over
the session stream (about every 150 ms): copy text in a local app, then focus
the session window to send the copy to that host. Text copied on the host
reaches the local clipboard even if you switch away before it arrives.
View-only sessions keep their session clipboards separate.

### File transfer

Start Computer Link hosting on the other computer. Use `--via lan` to require
a local-network transfer. Source files stay where they are. When both devices
support lossless compression, file sends, downloads, and folder sync use it
automatically. The saved file is byte-for-byte identical to the original.
Chunks that would grow with compression are sent as-is. Transfers with older
versions still work without compression.

```sh
cl send room-pc report.pdf photos.zip ~/Photos
cl send room-pc --to ~/Documents/Work report.pdf
cl send room-pc --verify ~/Photos
cl send room-pc --via lan --to "D:\Backups" disk.img

cl get room-pc ~/Documents/report.pdf ~/Photos
cl get room-pc --to ~/Downloads --via lan "D:\Exports\clip.mp4"
```

For `cl send`, `--to` names an existing folder on the host (`~` and relative
paths start at the host's home folder). Every sent file is checked end-to-end
with SHA-256 (including resumed portions), and sent folders are checked against
the destination after copying so any missing or differing file is re-sent and
re-verified. If a previous transfer already copied some files, identical files
at the destination are detected by SHA-256 and skipped without re-transferring
(files with the same name but different content are still saved under a numbered
name). Pass `--verify` for strict mode, which fails if the host is too old
to verify or if a destination folder contains extra items not in the original.
For `cl get`, `--to` names an existing
folder on this computer (defaulting to this computer's received-files folder,
Downloads unless changed). `--via` works like it does for `cl connect`: `auto`
(the default) uses your LAN when both computers share one and falls back to
Tailscale, `lan` fails instead of using Tailscale, and `tailscale` never uses
the LAN. LAN transfers pair over Tailscale first, the same way LAN desktop
sessions do, so only your own devices can transfer files. They also use the
saved pairing when Tailscale can't reach the host (see
[LAN sessions](#lan-sessions)). When the speed limit is **Unlimited** (no
`--limit`), `cl send` and folder pushes automatically open both wired LAN
(Ethernet) and Wi-Fi connections simultaneously whenever both can reach the
host, striping large files (4 MB and up) across both links and distributing
smaller files across them for combined throughput; if one link drops
mid-transfer, the remaining link finishes the rest of the file without
restarting. Setting a speed limit (`--limit`) keeps transfers on the single
fastest path. In the launcher's speed menu, you can enter a fractional limit
such as `0.025` MB/s. The launcher remembers that value for future transfers.

The host saves received files in its Downloads folder (`XDG_DOWNLOAD_DIR` on
Linux). To choose another folder, open **Settings → Received files** in
the host's launcher, click **Browse…** (or enter a path such as `~/Received`
and click **Use folder**; `~` and relative paths start at the home folder). **Use Downloads** switches back. In the launcher's remote
browser (**Choose…** or **Get files…**), shortcut buttons list the host's home,
Downloads, received-files folder, and mounted drives (drive letters on Windows,
`/Volumes` on macOS, and mounted drives on Linux) so you can switch drives
directly. The change applies to the next file, without restarting the host. If
the chosen folder goes missing (for example, an unplugged drive), transfers
fail instead of recreating it. Individual files never replace an existing file:
a second `report.pdf` is saved as `report (1).pdf`. Characters that aren't
valid in file names on Windows are replaced with `_`, and reserved device
names receive an `_` prefix. Both `cl send` and
`cl get` accept files and folders; folders are copied into a folder of the same
name without deleting anything. Transfers are accepted only from your own
Tailscale devices, the same as desktop sessions.

#### Large files

- **Space is checked first.** Before the first byte arrives, the host reserves
  room for the whole file. A full disk, or a FAT32 drive given a file of 4 GB or
  more, fails at once instead of partway through. (macOS hosts can't check
  this.)
- **Interrupted files continue.** When the connection drops during a `cl send`,
  a launcher send or an MCP `send_files` call, the sender reconnects for up to
  2 minutes and the file continues from where the host's copy ends. It gives
  up after the connection drops 5 times in a row without getting further.
  Files dropped on a session window don't reconnect, because the session has
  ended. Drop the same file again in a new session and it continues.
- **Where the partial copy lives.** The host keeps the partial copy in the
  destination folder as a hidden `.ord-….part` file, next to a `.ord-….resume`
  file that records how much of it is safely on disk. It flushes the copy to
  disk every 128 MB. A file that changes on the sender (a new modification
  time or size) starts over instead of continuing. Partial copies that aren't
  resumed within 7 days are deleted on the next transfer into that folder.
  Hosts older than this release don't keep partial copies, and a transfer to
  them that stops partway leaves nothing behind.
- **Progress.** The sender logs it every 5 seconds, with the rate and the time
  left. The launcher's **Sessions** list shows the latest line.

### Scheduled backups

If you created scheduled backups in an earlier release, the **Backups** card
still lists them. You can change their schedules, run them now, or remove them.
Removing a schedule leaves previously copied files on the host.

- **Backups only run while the launcher is open**, minimized windows included.
  There's no background service. A backup that came due while the launcher
  was closed runs soon after it opens.
- **Nothing is ever deleted on the host.** Each run is a one-way push, like
  `cl sync` without `--delete`. New and changed files are copied, a changed
  file replaces the host's older copy, and files deleted here stay on the host.
- **It waits for the device.** A due backup starts once the device is hosting.
  A busy desktop is fine, because syncing doesn't use it. Backups run one at a
  time, and each uses the **Connect over** choice for its device. A failed backup
  tries again after 15 minutes. Hover over a backup for its folders and when it
  runs next.
- The list is kept in `backups.json` in Computer Link's data folder. The
  launcher waits for a running backup to finish before it restarts for an
  update.

### Folder sync

`cl sync` mirrors a folder from this computer to a hosting device (a push), or
from the device to this computer with `--pull`. Each run copies only the files
that are new or changed, compared by size and modification time. It uses the
same LAN-or-Tailscale path and access rules as `cl send`.

```sh
cl sync room-pc ~/Photos                       # into Photos in its received-files folder
cl sync room-pc ~/Projects/site ~/Backups/site --delete --exclude node_modules
cl sync room-pc ~/Notes ~/Notes --watch        # keep syncing until Ctrl+C
cl sync room-pc ./reports --pull "D:\Reports" -n # list what a pull would change
```

- **It is a one-way mirror.** New and changed files are copied to the
  destination and replace what is there. Each copy keeps the source's
  modification time, so the next run sees it as unchanged. A file changed only
  at the destination is overwritten by the source's copy the next time that
  file is synced. Nothing is ever copied back.
- **Deleting is opt-in.** Without `--delete`, files that exist only at the
  destination stay. With it, they are removed, along with empty folders the
  source doesn't have. Sync refuses to delete anything when the source is
  empty (an unplugged drive, for example), and skips deleting for that run if
  part of the source couldn't be read.
- **The remote folder.** `~` and relative paths start at the host's home
  folder. The folder that holds it must exist, and the folder itself is
  created when missing. Without a remote folder, a push goes to a folder named
  like the local one in the host's received-files folder. A pull needs a remote
  folder, and creates the local folder when it is missing.
- **`--dry-run`** (`-n`) lists the copies and deletions without making them.
- **`--exclude NAME`** leaves out files and folders with that name on both
  sides, so they are neither copied nor deleted. `*` and `?` are wildcards, as
  in `--exclude '*.tmp'`. Repeat it for more names.
- **`--watch`** syncs, then keeps checking the source and syncs again once a
  change has settled. It checks a local source every 2 seconds and a remote
  source (`--pull`) every 10 seconds, and does a full sync every 10 minutes
  either way. That also repairs changes made at the destination. It
  reconnects by itself if the connection drops.
- **Large files resume.** Copies use the same partial files as `cl send`. A
  copy cut off partway continues from there on the next run, or after an
  automatic reconnect.
- **What is skipped.** Links (and anything under a linked folder) are neither
  followed nor copied. Names that aren't valid Unicode are also skipped, and so
  are names the destination can't hold, such as `a:b` on Windows. Sync never
  writes or deletes through a link at the destination.

A pull reads files from the host. Like everything else here, it is open only
to your own Tailscale devices, or to LAN connections that paired over
Tailscale before.

| Shortcut | Action |
| --- | --- |
| Ctrl+Alt+G | Capture or release the mouse |
| Ctrl+Alt+F | Fullscreen |
| Ctrl+Alt+M | Mute or unmute the host's sound |
| Ctrl+Alt+I | Start or stop sharing the viewer's default microphone |
| Ctrl+Alt+S | Show or hide the stats HUD |
| Ctrl+Alt+K | Switch whether Alt+Tab and the Windows key go to the host |
| Ctrl+Alt+Q | Disconnect |

The pointer is drawn by your computer, so it moves with no delay and takes the
host's shape (arrow, text cursor, hand, and so on). While the mouse is captured
(Ctrl+Alt+G) the host draws its pointer into the picture instead. macOS hosts
and `--view-only` sessions always show the host's pointer in the picture.

While you have a desktop session open, the launcher shows **Show** and
**Mute** beside **Disconnect** on the selected device (and again on that
session's row). **Show** brings the session window forward. **Mute** only
silences this computer; the host keeps playing. The window title shows
"muted" while mute is on.

To send the viewer's microphone, click **Share mic** on the selected device
during an interactive desktop session, or start with `cl connect DEVICE --mic`.
The viewer displays **MIC ON** while sharing, including in fullscreen. Switching
windows leaves it live. **Stop mic** stops capture. Reconnecting resets sharing
to off. Hover over **Retry mic** for the last error. See the
[host input setup](../README.md#share-your-microphone) for the device to
select in the remote app.

The client prints frame rate, bitrate, round-trip time and frame jitter every
five seconds, followed by where each frame's time went: `encode` (screen
capture until the host's encoder finished), `host queue` (waiting on the host
before sending), `transfer` (how long the frame's bytes took to arrive) and
`decode` (until the picture reached the video sink). The host stages appear
only when both computers run a version that sends them. Comparing these
numbers shows which part of the path a laggy session is losing time in. The
client also warns if Tailscale is relaying traffic instead of connecting
directly (relayed traffic adds delay, which matters most for gaming).

If an established desktop connection times out, the viewer keeps its window
open and tries to reconnect for up to 20 seconds. Closing the window or
pressing Ctrl+Alt+Q ends the session, including during reconnection.

`--profile work` and `--profile game` select separate remote modes. Work is
60 fps. Game is 60 fps as well, and 120 fps on a wired LAN when both computers
use a hardware codec. In the launcher, the Mode switch (`Work` or `Game`) is
saved per device. The FPS control (`Auto`, `60`, or `120`, also
`--fps auto|60|120`) is saved per device too: Auto keeps the Game/hardware
behavior above, but asks for 60 when this computer is on battery or its
fastest screen is below 90 Hz. 60 always asks for 60, and 120 asks for 120 when the viewer
has a hardware decoder. The host still clamps by path and mode.

- **Work** focuses on crisp text and UI clarity and uses more of the link's
  available bandwidth (up to 100 Mbit/s on direct LAN and 80 Mbit/s over
  Tailscale). It picks higher-quality encoder presets (`preset=p5`,
  `low-latency` on NVENC, `target-usage=4` on VA-API/QSV, `veryfast` on x264),
  gives keyframes and redraw bursts a 4-frame VBV budget (2 frames when
  either computer is on Wi-Fi), and allows wider
  retransmit windows (180 ms host stale-frame age and up to 480 ms viewer
  reorder grace) so one lost frame can be retransmitted on a long-distance or
  relayed path. Audio waits up to 80 ms, which covers a jitter spike on hotel Wi-Fi.
- **Game** focuses on minimum input-to-photon latency. On a wired LAN it
  captures at 120 fps and may climb to 120 Mbit/s, so each picture still has
  about as many bits as 60 fps at 80 Mbit/s and the wait for the next capture
  is half as long. Wi-Fi stays at 60 fps and 80 Mbit/s, and Tailscale at
  60 fps and 60 Mbit/s. It picks the fastest encoder presets (`preset=p1`,
  `ultra-low-latency`, multi-pass off and spatial AQ off on NVENC,
  `target-usage=7` on VA-API/QSV, `speed` on AMF, `ultrafast` on x264) and
  holds a one-frame VBV on a wired LAN, on Wi-Fi, and on a long round trip
  (two frames on a short Tailscale path), so a keyframe cannot take an extra
  picture's time to leave the NIC. It keeps about 15% of the link unused so
  queues stay empty, and recovers quickly on stalls (60 ms stale-frame age and
  at most 60 ms viewer reorder grace). Sound is 5 ms Opus with 10 ms capture
  and playback buffers. On a Mac the picture waits one frame at the capture
  rate and is shown on that clock, so a frame that arrives early does not make
  the next late one feel like a hitch, and captured mouse motion is delivered
  as it happens instead of combined into one event per screen refresh. It
  starts in borderless fullscreen by default (`--windowed` or the
  launcher's **Fullscreen** switch overrides this), captures the mouse
  automatically so first-person and 3D games receive true relative deltas
  instead of absolute jumps. On a Linux X11 or Windows host the mouse is captured only
  while the host hides its pointer, as games do while you aim, and is free to leave the
  window while the pointer shows (menus, the desktop); capture ends with the
  pointer back where it was. Other hosts don't report their pointer, so the
  mouse stays captured. `Ctrl+Alt+G` releases or re-captures anytime (until the
  host's pointer next appears or disappears), and Alt+Tab releases while
  unfocused and re-captures when returning. The session also forwards up to
  four game controllers with rumble feedback. While the mouse is free, move the
  mouse to reveal the **Exit fullscreen** and **Send Alt+Tab** buttons.

Game controller forwarding runs automatically during interactive Game sessions
(off in `--view-only` and Work mode). Plugged-in controllers are read on Linux,
Windows, and macOS viewers (using native GameController and CoreHaptics on
macOS) and exposed on Linux hosts via `/dev/uinput` and on
Windows hosts via the signed usbip-win2 client or an existing ViGEmBus
installation. USB/IP is experimental and takes priority when installed.
Set `COMPUTER_LINK_GAMEPAD=vigem` to use ViGEmBus explicitly. Unfocusing
the viewer window centers sticks, releases held buttons, and stops rumble without
unplugging the virtual controller; closing or disconnecting unplugs it cleanly.
macOS hosts cannot create virtual controllers because Apple restricts
`IOHIDUserDevice` to a special entitlement, while macOS viewers can play on
Linux and Windows hosts. Run `cl config` on Linux or Windows hosts to check or
set up controller hosting.

Both modes stream 128 kbit/s Opus audio and show the newest decoded frame
immediately on the client with zero playout delay (on a Mac, Game holds one
frame). Game audio packets are 5 ms and the capture and playback devices hold
10 ms; Work audio packets are 10 ms and the devices hold 20 ms, with the
playback queue allowed to reach 80 ms. Each video frame goes on its
own QUIC stream. The viewer reports queueing delay every 50 ms, and the host
combines that feedback with measured delivered throughput, app-limited
detection (so static screens do not inflate the target rate blindly) and
Quinn's BBR path stats (`cwnd`, `min_rtt`, loss) to ramp up quickly on fast
links and snap cleanly below bottlenecks during congestion. Sound waiting to
play is capped at that same queue, and mouse movement that piles up is merged, so neither
can fall behind for the rest of a session.

This build uses desktop protocol version 2. Both computers need it: an older
build refuses its requests (sessions, power, files, previews and remote
updates) with a version-mismatch error until it updates itself.

Direct LAN desktop sessions on Ethernet start at 50 Mbit/s in Work mode and
45 Mbit/s in Game mode. If either computer is on Wi-Fi, or the link's round
trip is long, the session starts at 12 Mbit/s and then probes up to that
path's ceiling (120 Mbit/s for wired LAN Game, 80 Mbit/s for Wi-Fi Game,
60 Mbit/s for Game over Tailscale). That keeps the first frames from filling
an access point's queue. On a direct LAN the host also opens Quinn's
congestion window wide enough that a video frame leaves in one burst instead
of being paced out over the whole frame.
Desktop packets are marked as interactive video, so Wi-Fi can keep them ahead
of bulk traffic. The measured bitrate can be lower when little on screen
changes. The host scales its QUIC send window to the bitrate it is sending
and the measured round-trip time, and widens the window as the bitrate climbs,
so a fast link can still fill its capacity without opening a multi-second queue.

The host and viewer choose hardware independently. On Linux, the host can use
NVENC, VA-API, Intel Quick Sync or Vulkan Video. The viewer can also use NVDEC
and Video4Linux2 decoding. If automatic playback fails, the viewer reconnects
with the next decoder, using software if the hardware choices fail. It also
tries the next decoder after eight seconds of incoming video with no frames
reaching the video sink.
Hardware decoders are fast and keep CPU use low; Game on a wired LAN can ask
for 120 fps with them. Software decoders (FFmpeg, then OpenH264) use the CPU,
stay at 60 fps in Game, and are the reliable fallback when hardware misbehaves.
In the launcher, Advanced → Decoder and the host Encoder menu show those
trade-offs on hover.
`cl config --check` lists the candidates found on each machine. The connection
log names the encoder and decoder selected for the session.

The launcher's Picture row turns Contrast and Color on or off and chooses
Subtle or Strong. Subtle is a small lift (contrast 1.025, color 1.04). Strong
is larger (contrast 1.08, color 1.12). OpenGL viewers apply it on the video
sink, with no extra element or queue, and a change updates a session that is
already open. `cl connect` starts at Subtle with both on. `--no-contrast`,
`--no-color` and `--picture strong` change that. The Windows Direct3D sink has
no color controls, so that viewer leaves the decoded picture unchanged.

On a direct cable, check that the link runs at gigabit
(`cat /sys/class/net/<interface>/speed` should print `1000`). A link that falls
back to 100 Mbit/s, usually because of a damaged cable or a loose plug, spends
about 5 ms sending each frame of motion instead of half a millisecond.

Options: `--port` on every command, `cl host --encoder x264enc` and
`cl connect --decoder avdec_h264` to force an element, `cl connect --view-only`
to watch without sending input, `cl connect --fullscreen` / `--windowed`
to override whether a session starts fullscreen, `cl connect --system-keys always`
to send Alt+Tab to the host in a window too, and `cl connect --no-contrast`,
`--no-color` and `--picture strong` for the viewer's picture. `RUST_LOG=computer_link=debug`
shows more detail. Fatal command errors appear on stderr even with `RUST_LOG=off`.

### Alt+Tab and system shortcuts

In a fullscreen session, Alt+Tab, the
Windows key (and Win+key shortcuts), Alt+Esc, Ctrl+Esc, Ctrl+Shift+Esc,
Alt+Space and Alt+F4 go to the host instead of the computer you are sitting
at. On a Mac viewer, Cmd+Tab, Cmd+\` and Cmd+Space go to the host (Option+Tab
always reaches the host as Alt+Tab). In a window they stay on your computer, so
Alt+Tab still switches between your own windows. Change this in Settings →
**Send Alt+Tab in** (**Fullscreen only** or **Window and fullscreen**), with
`cl connect --system-keys fullscreen|always`, or for the current session with
Ctrl+Alt+K or the **Send Alt+Tab** button that appears next to **Exit
fullscreen** when you move the mouse. Ctrl+Alt+K holds until the window next
enters or leaves fullscreen. All Ctrl+Alt shortcuts keep working while the
keys go to the host, and switching away (or leaving fullscreen) gives them
back.

How each viewer takes the keys: Windows uses a low-level keyboard hook
(Ctrl+Alt+Del and Win+L still reach Windows); Linux grabs the keyboard on
X11, which a Wayland desktop may not allow for XWayland windows (GNOME asks
or refuses), so there Alt+Tab can stay local; macOS uses an event tap and
needs Computer Link allowed under System Settings → Privacy & Security →
Accessibility. Without that permission Cmd+Tab stays on the Mac and the
session log says so.

### Clicks that do nothing on a Windows host

Windows ignores input from ordinary programs while the pointer or focus is on a
window with higher rights, such as Task Manager or a Windows Security prompt. A
prompt that opens under the pointer can even stop it from moving.

Run `cl config` on the Windows computer, or **Set up** in **Setup and
diagnostics…**, and accept **Administrator windows**. Windows asks for
administrator permission once. This installs a small helper that passes on the
viewer's mouse and keyboard with administrator rights. It runs only during
desktop sessions, and the rest of Computer Link stays an ordinary program. The
next session uses it.

With the helper, anyone who can control this computer through Computer Link can
also use its administrator windows. A program already running as you could take
over the host to do the same. `cl uninstall` offers to remove the helper.

Windows' own administrator (UAC) prompts and the sign-in screen still need
someone at the computer. The background host's log says when the helper is in
use or did not start.

### Performance logging

On Linux, the desktop viewer shows received FPS, video bitrate, and network
round-trip time stacked in the right black border. New windows leave room
for the stats, which first appear after about five seconds. Resizing or
going fullscreen can hide the stats if the right border becomes too narrow.

The viewer automatically saves streaming measurements from sessions opened via
the launcher or `cl connect`. Run `cl performance` on the viewing computer to
find the `performance.jsonl` file.

The app saves one row about every five seconds while streaming. Each row
contains the viewer build, received video frame rate and bitrate, network
round-trip time, average and maximum frame arrival jitter, and the stage times
above when they were measured (`encode_ms`, `host_queue_ms`,
`transfer_avg_ms`, `transfer_max_ms`, `decode_avg_ms`, `decode_max_ms`). The file
contains no timestamps, session IDs, names, addresses, input events, or
screen, audio, clipboard, or file contents. Computer Link stores the file
locally for you to share if you choose. At 256 KiB, the app discards the oldest
half of the log to make room for new samples.

To collect new samples on one computer, run `cl performance master` there
and keep Computer Link hosting enabled. On each other viewing computer,
run `cl performance forward <master-device>` with the master's Tailscale
name or IP address. Use `--port` if the master hosts on a custom port.
Both computers must run a version that supports forwarding and be signed
in to Tailscale as the same user. Forwarded samples include the stage times
when both computers run a version that records them; older versions still
exchange the other measurements. Forwarding applies to new viewer sessions.

The master adds received samples to its own `performance.jsonl`. The viewer
keeps its local log when the master is unreachable. Forwarding sends new
samples as they arrive, with no replay of older records.

### Tailscale CLI log

Every Computer Link process (the launcher, the host, `cl connect` and `cl mcp`)
appends one line per Tailscale command-line call to `tailscale-cli.jsonl` in
Computer Link's data directory (`~/Library/Application Support/computer-link`
on macOS, `${XDG_DATA_HOME:-$HOME/.local/share}/computer-link` on Linux,
`%APPDATA%\computer-link\data` on Windows). Each line has the UTC time, the
process ID and command, the Tailscale arguments, how long the call waited for
another call in the same process (`waited_ms`, macOS only, where calls run one
at a time) and how long it ran (`ms`),
whether it worked and its error, and the Tailscale state a status call
returned (`state`, plus `state_was` when it changed). Calls from different
processes that overlap show up as close `utc` times with different `pid`s. At
1 MiB the file moves to `tailscale-cli.1.jsonl` and a new one starts.

Each process's own log also warns about calls that fail or take over 2 s, and
about more than 20 calls in a minute. This is useful on macOS, where the
`tailscale` command is the Tailscale app itself and every call asks macOS to
start the Tailscale VPN, even after you turned it off.

## Coding agents

`cl mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server
on stdin and stdout. It supports the `2026-07-28` discovery protocol and
the `initialize` handshake used by older clients. Claude Code, Codex, and
T3 Code can use it to work with your devices.

| Tool | What it does |
| --- | --- |
| `list_devices` | Lists your devices, as `cl devices` does |
| `list_monitors` | Lists connected monitors on this computer or a hosting device, as `cl monitors list` does (optional `device`, `port`) |
| `send_files` | Sends files or folders to a device, as `cl send` does, with optional `to`, `create_dirs`, `verify` and `via` |
| `get_files` | Downloads files or folders from a device, as `cl get` does, with optional `to` and `via` |
| `sync_folder` | Syncs a folder to or from a device once, as `cl sync` does, with `direction` (`push` or `pull`), `delete`, `dry_run`, `exclude` and `via` |
| `run_command` | Runs a non-interactive shell command over SSH on one of your Tailscale computers and returns the exit code, stdout, and stderr. Accepts optional `cwd` and `shell` (`default`, `powershell`, `cmd`, `bash`, `sh`; `powershell` takes the bare script and delivers it unchanged), or a local `script_file` instead of `command`. Use Render Link for compute pool jobs |
| `launch_app` | Starts a GUI program on a device (prefers Computer Link hosting; SSH fallback). Prefer this over `run_command` for apps with windows |
| `start_session` | Opens a desktop session window on this computer, as `cl connect` does, and waits until it connects. You control the session |
| `recover_device` | Diagnoses a slow computer over SSH and can pause or resume its Computer Link update build. See [recovery](#reach-a-computer-that-stopped-answering). |
| `open_launcher` | Opens the Computer Link window, or brings it to the front |
| `wake_device` | Sends a Wake-on-LAN magic packet using saved Power dialog MAC/relay settings (or explicit `mac`/`via`), with optional `wait_online_seconds` — useful for waking sleeping T3 Code linked environments |
| `preview_screen` | Returns a JPEG from a hosting `device`. Optional arguments are `monitor`, `width` (320–2560), `via` and `port`. |
| `cl_<command>` | Runs a public command with a string array in `args`. See [CLI and MCP controls](../README.md#cli-and-mcp-controls). |
| `cl_job` | Reads, sends input to or stops a background command by ID within this MCP connection. |
| `computer_use_start` | Shows the agent one open app, on this computer or on a hosting `device`: a screenshot with numbered controls in Freefall, or a window image with `foreground: true`. See [Computer use](#computer-use) |
| `computer_use_step` | Types and presses controls in that app (`lines`, such as `type #1 "text"` or `press #3`), then shows the result |
| `computer_use_stop` | Ends the task |

`cl config` registers the server under the name `computer-link` for each agent it finds,
pointing at the installed program (Linux) or `computer-link.exe` (Windows):

- Claude Code: `claude mcp add --scope user computer-link -- <program> mcp`, which writes
  `~/.claude.json`.
- Codex: an `[mcp_servers.computer-link]` table in `~/.codex/config.toml` (or
  `$CODEX_HOME/config.toml`), with `tool_timeout_sec = 600` so that large
  files have time to send. The rest of the file is kept.
- T3 Code: read-only status check of `~/.t3/userdata/settings.json` (or
  `$T3_HOME/userdata/settings.json`). Computer Link never edits T3 Code's live
  settings file directly; configure or update `computer-link` inside T3 Code
  (Settings → MCP Servers or `t3_mcp_server_update`). In T3 Code, use T3
  `delegate_task(environmentId)` for multi-step coding on a linked machine and
  Computer Link for fast LAN sync, GPU/RAM-guarded `pool_*` offload,
  `wake_device`, and GUI `launch_app` / `start_session`.

An existing server named `computer-link` that doesn't run Computer Link is left
alone. To register
by hand, or with another MCP client, run `cl mcp` (or the full path to
`computer-link` followed by `mcp`) as a stdio server. Restart the agent after registering.
The desktop and file tools reach other devices over Tailscale (or the LAN after Tailscale
pairing), the same as the terminal commands, so hosts still accept only your
own devices. A session started by an agent logs to
`agent-session-<device>.log` in Computer Link's data directory.

Computer Link records tool calls on the agent’s computer. Run
`cl mcp log` to see the newest 50 tool calls: the UTC time, the agent, the tool
and its arguments, and whether it worked. `-n 200` shows more, `--all` adds
messages that run no tool, such as `tools/list`, and `--json` prints JSON. A
call with `no answer` is still running, or its agent quit first. The log is
`mcp-commands.jsonl` in Computer Link's data directory. At 5 MiB it moves to
`mcp-commands.1.jsonl` and a new one starts. It keeps arguments, including whole
`run_command` command lines, so a password typed into a command ends up in it.
On Linux and macOS only your account can read the file. Command output isn't
logged. Terminal commands an agent runs itself, such as `cl send`, don't go
through `cl mcp` and aren't in the log.

For `computer_use_step`, the log keeps only the length of typed text. The `cl_*` tools omit `stdin` from the log. Other arguments can appear in full.

### Computer use

Agents can see and operate an app's window, on this computer or on another of your computers that
is hosting. It is off until you allow an app, on the computer that has it:

```sh
cl computer-use allow gedit   # one app, by its program name
cl computer-use allow --all   # background access to any app
cl computer-use               # grants and installed tools
cl computer-use deny gedit
cl computer-use off
```

`allow` asks first. `--yes` skips the question, for an agent you told to do this. What the agent
sees goes to the company that runs its model, such as Anthropic or OpenAI. No other company gets
it. Changes apply from the next task, without a restart.

By default, Computer Link uses [Freefall](https://github.com/walidboulanouar/freefall) 0.3 or later for this,
which you install on the computer to be controlled:

| | Install | What works |
| --- | --- | --- |
| Linux (x86-64) | Save the AppImage from the [releases page](https://github.com/walidboulanouar/freefall/releases) as `~/.local/bin/freefall`, or run Freefall's installer | Pressing, focusing and typing into controls the app lists for accessibility. Clicks at a position and keyboard shortcuts don't work |
| Windows (x64) | Run the MSI from the releases page | The same, plus clicks at a position and plain keys |
| macOS | | Not available yet: Freefall's Mac app has no command Computer Link can use |

For Freefall somewhere else, add `--freefall PATH` to `cl computer-use allow` once. On Linux,
Computer Link unpacks the AppImage into its data directory (about 280 MB) and does so again after
you update it.

- The agent sees and operates only the app it named, in the background. Your pointer doesn't move.
  Windows of password managers are blacked out, and password fields are never read.
- Freefall asks before it sends, deletes, pays, signs in or closes a window. An agent can't answer
  that question, so the step is refused and the task ends. Do that step yourself.
- Press Esc twice on the controlled computer to stop. A task also ends when its agent quits, after
  5 minutes without a step, or after 30 minutes.
- Without Freefall, or on a Mac, everything else in Computer Link works as before.

### Foreground control

Use this mode only when you want an agent to operate the focused window with
your real pointer and keyboard. It needs a separate, app-specific grant, even
if you already allowed all apps in Freefall.

```sh
cl computer-use allow gedit --foreground
cl computer-use session gedit --foreground
```

Use the program's process name. Keep that window focused and fully on screen
when starting the session and during each step. For MCP, pass `foreground: true`
to `computer_use_start`. For a remote computer, add `--device NAME` to the CLI
session or set `device` on the MCP call. Only remote sessions accept `--port`.
The host checks its own grants and runs its own tools. `deny APP` removes named
grants in both modes. `off` clears all grants.

The first response names the selected server. Each step accepts one line.
These examples are JSON arrays for CLI stdin or the MCP `lines` argument.

```json
["click 80 45"]
["type \"hello\""]
["done"]
```

Coordinates start at the image's top left. Text is limited to 1–256 printable
ASCII characters per step. A change of window or geometry detected before input
ends the session. Focus can still change during input. The image may include
overlays or sensitive text. There is no Freefall confirmation or double-Esc
shortcut. End the session with `computer_use_stop` or close CLI stdin.

#### Foreground installation

On the computer being controlled, run `cl computer-use status` to find the
foreground environment's `bin` or `Scripts` directory. Create a Python 3.11+
virtual environment in its **parent** directory. For example, on Linux X11
with Python, venv, Tk, PyGObject, AT-SPI, xdotool, ImageMagick and scrot installed:

```sh
envdir="${XDG_DATA_HOME:-$HOME/.local/share}/computer-link/foreground"
python3 -m venv --system-site-packages "$envdir"
"$envdir/bin/python" -m pip install 'mcp>=1.30,<2' 'mcp-pyautogui==0.0.6' 'pywinctl==0.4.1' 'pillow>=10' psutil
"$envdir/bin/python" -m pip install --no-deps 'git+https://github.com/tyy130/linux-computer-use.git@24a06c4b2f2cd902efdbfddd2bba24b68d8be8dc'
```

On Linux, [linux-computer-use](https://github.com/tyy130/linux-computer-use)
is preferred. If xdotool is missing or the first server cannot initialize or
capture the window, Computer Link tries [mcp-pyautogui](https://github.com/hathibelagal-dev/mcp-pyautogui).
Windows and macOS use mcp-pyautogui directly. Install the same Python packages
from the first pip command with the environment's Python, skipping the Linux
server. On macOS, allow Accessibility and Screen Recording for the controlling
process. After the first image, a backend failure ends the session. Check the
window before trying again because an action may already have happened.

### Agent activity and SSH

The launcher shows the same log in the Screen card's **Agents** view (after
**Preview** and **Choose Monitor**). For the selected computer it lists:

- the agents using `cl mcp` there right now, and the tool each one is
  running;
- on this computer, whether Claude Code and Codex are set up to use
  Computer Link (`cl config` fixes them);
- every call from or to that computer: **Outgoing** calls its own agents
  made, and **Incoming** calls agents on your other computers made to it.
  Click a call to see its arguments and how it ended.

Incoming calls come from the other computers' logs, so the launcher asks
each hosting computer for its log every few seconds while the view is open.
A computer that is offline, not hosting, or running an older Computer Link
can't be asked, and its agents' calls are missing until it can.

`recover_device` does what `cl recover` does.
`{"action":"diagnose","device":"box"}` changes nothing on the device and
returns each route's state with the device's load, memory and largest
processes. A `total_timeout_seconds` above 60, or `"background":true`, returns
a `job_id` at once, and `{"action":"status","job_id":"..."}` returns the
result when it is ready, so a long wait never blocks a tool call.
`{"action":"relieve","device":"box","resume_after_seconds":180}` pauses only
the update build Computer Link started there and reports the result.
`{"action":"resume","device":"box"}`
resumes it early. Call `relieve` only when the user asks for it.

`run_command` requires OpenSSH on the agent's computer and a working SSH
login on the destination. Set up and verify that login using the destination's
Tailscale IP before using the tool. The SSH host key must already be trusted,
and authentication must work without a prompt. Computer Link hosting is optional for
this tool. `launch_app` prefers hosting when the destination is hosting Computer
Link, and uses the same SSH requirements only as a fallback.

For example, `{"device":"room-pc","program":"C:\\\\Windows\\\\System32\\\\notepad.exe"}`
starts Notepad on room-pc.

For example, `{"device":"room-pc","command":"hostname","user":"sam"}` runs
`hostname` as `sam`. Without `user`, the tool uses the user name saved
for that computer in the launcher's Terminal, or else your SSH configuration for
the device name or Tailscale IP. A LAN connection retains the selected SSH
identity, port and host key checks. `timeout_seconds` defaults to 120 and accepts 1–570. The tool
returns up to 32 KiB each of stdout and stderr: the first 8 KiB and the last
24 KiB, with flags indicating when anything between was left out. On timeout
the tool returns the output so far and closes its SSH connection. The remote
command may still be running.

Cancelling a tool call in the agent stops its transfer, sync or SSH connection,
but a remote command may keep running. Tools refuse arguments they don't know,
so a misspelled `dry_run` can't make a sync change files. If a host doesn't
answer a `launch_app` request, the app may have started, so the tool says so
instead of launching it again over SSH.

## Share internet over Ethernet

On Linux with NetworkManager, or on Windows, open the launcher's gear menu,
choose **Internet sharing…**, and turn on the switch for the Ethernet port
connected to the other computer. Use a direct cable or an isolated switch and
leave the other computer's IPv4 settings on automatic (DHCP). The sharing
computer uses its existing internet connection, such as Wi-Fi, as the uplink.
Either computer can share, whichever OS it runs. The switch refuses only the
port this computer reaches the internet through (its preferred default route,
ignoring Tailscale). A port with a backup gateway, such as a direct cable that
already has static addresses, can be shared; sharing replaces those addresses
with automatic ones.

On Linux, NetworkManager saves the setting and starts sharing when the port is
available, including after reboot and while Computer Link is closed. Turn the
same switch off to stop sharing and remove the saved profile. NetworkManager
must be able to manage the port, and its IPv4 sharing support requires
`dnsmasq`. If ufw is on, it drops the shared traffic by default; the dialog
shows the `ufw allow in on <port>` and `ufw route allow in on <port>` commands
that let it through.

On Windows, the switch uses Internet Connection Sharing. Windows asks for
administrator permission on each change. It shares the connection that
currently carries this computer's default route, gives the Ethernet port the
address 192.168.137.1, and hands out 192.168.137.x addresses. Windows shares
with only one port at a time, so turning on a second port moves sharing there.
Computer Link also turns on ICS's setting to keep sharing on after reboot.
If you later switch this computer's uplink, for example from Wi-Fi to another
network adapter, turn the switch off and on again to share the new one.
Turning the switch off sets the port back to automatic addressing.

## LAN sessions

A desktop session pairs over Tailscale, then streams over the LAN when the host
has an address on the same subnet as the viewer. This skips Tailscale's
WireGuard tunnel and its smaller packets (the session stays encrypted by QUIC),
and works on home Wi-Fi, a wired network, or a
direct Ethernet cable between the two computers (their automatic `169.254.x.x`
addresses count as a LAN). When the computers share more than one network, such
as a cable and Wi-Fi, the viewer tries them all and streams over the one with
the lowest round-trip time.

Saving a new LAN pairing is best effort. If another viewer holds the pairing
file lock for too long, the connection can still proceed with its current
ticket.

```sh
cl connect room-pc                 # LAN if possible, otherwise Tailscale
cl connect room-pc --via lan       # LAN or fail
cl connect room-pc --via tailscale # Tailscale only
```

The launcher's **Connect over** buttons set the same choice, for the selected
computer. The choice is shared with that computer: the other launcher shows
it and uses it to connect back, so picking **LAN only** on either computer
means LAN only in both directions. The newer choice wins. It reaches the other
computer at the next device refresh (within about 15 seconds) when either
computer is hosting. Backups use the choice for their computer. **Sessions** and the **Screen**
preview show **Tailscale** for tunneled connections. For direct connections,
they show the viewer's interface type (**Wi-Fi** or **Ethernet**), or **Local
network** when the interface type is unknown.

The host listens on UDP 47820 on all its IPv4 addresses. A connection from a
LAN address is accepted only with a single-use ticket that expires after 20
seconds, or with a saved LAN key. The host gives the ticket, a LAN key for the
viewer's device, its LAN addresses and its TLS certificate to an authorized
viewer over Tailscale, and the viewer checks that certificate on the LAN
connection. Other devices on the LAN cannot start a session.

### Keep Wi-Fi connected alongside a direct Ethernet cable

Wi-Fi can carry internet traffic while Computer Link uses the cable to reach
the other computer. Computer Link tests the available LAN paths without
changing adapter settings or the default internet route.

If Windows disconnects Wi-Fi when the cable is connected, open Local Group
Policy Editor and go to **Computer Configuration > Administrative Templates >
Network > Windows Connection Manager**. Set **Minimize the number of
simultaneous connections to the Internet or a Windows Domain** to **Disabled**
to allow both connections. On Windows, use `Get-NetAdapter` to check that both
adapters are up and `Find-NetRoute -RemoteIPAddress 1.1.1.1` to check which one
carries general internet traffic. See [Microsoft's connection policy
documentation](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-wcm#wcm_minimizeconnections).

### Without Tailscale

Once two computers connect over Tailscale (or when you pick **Local Wi-Fi (no
Tailscale)** under **Connect over** in the launcher while the host is online on
Tailscale), the viewer saves the host's LAN addresses, certificate and LAN key
(`lan-hosts.json` in Computer Link's data folder, `~/.local/share/computer-link`
on Linux). By default (**Auto**), connections prefer the direct local Wi-Fi or
Ethernet path on the same subnet over Tailscale, using the saved pairing
directly without touching Tailscale and re-pairing over Tailscale only if the
host's saved LAN address doesn't answer within a quarter of a second. If Tailscale later can't reach the host (one of the
computers lost its internet connection, or Tailscale isn't running), the viewer
connects over the LAN with that saved pairing instead. Pick **Tailscale only**
under **Connect over** for a computer to disable its saved local pairing and
require Tailscale again.
This works for desktop sessions, `cl send` and folder sync. The launcher still
lists such a host and marks it **Wi-Fi only**, **Ethernet only**, or **Local
network only** according to the viewer's interface. `cl devices` shows the host
too. Browsing the host's folders, power controls and the phone panel still need
Tailscale.

The host keeps listening on the LAN while Tailscale is down, and a LAN session
carries on when Tailscale drops. Pair each viewer once over Tailscale first: a
viewer that never paired with the host can't use the LAN without it. If the
host's LAN address changes while Tailscale is down, the saved pairing can't
find it until both are on Tailscale again.

The host keeps its certificate and a hash of each LAN key in `lan-host.json`
in its data folder. Pairing again replaces a device's older keys. Removing a
device from your tailnet (or tagging it, or signing it in as another user)
revokes its LAN key within a minute of the host next being on Tailscale, so
remove a lost or stolen device in the Tailscale admin console. Signing the
host in to a different Tailscale user forgets every key. To revoke every saved
pairing at once, delete `lan-host.json` on the host and restart hosting. Treat a
saved LAN key like a password for the host: besides desktop sessions, it lets
that device send and sync files into any folder the host user can write, not
only the received-files folder.

Both computers need this Computer Link build. The host's firewall must let UDP 47820 in
from the LAN. On Windows, run `cl config` again to update Computer Link's rule. With ufw
on Linux, `cl config` checks each of the host's LAN subnets and offers a rule
such as `sudo ufw allow from 192.168.1.0/24 to any port 47820 proto udp` for
each one that ufw doesn't let in. A rule that already allows the port from part
of a subnet counts, so a narrower rule you made yourself (one viewer's address,
for example) is left as it is. When ufw's rules can't be read without a
password, `cl config --yes` and the launcher's **Set up** only print the rule.

### What the ufw check counts as allowed

`cl config` reads `sudo ufw status verbose` once and judges UDP 47820 and TCP
47820 on `tailscale0` (from any Tailscale address) and UDP 47820 from each LAN
subnet the way ufw does: the first IPv4 rule that matches the traffic decides,
and the default incoming policy decides when none does. So:

- A default `allow (incoming)` policy counts, unless a `DENY` or `REJECT` rule
  above catches the traffic.
- `ALLOW` and `LIMIT` rules count. A `DENY` or `REJECT` rule above them wins.
- Rules for a single port, a port list (`22,47820/udp`), a range
  (`47000:48000/udp`), or no port at all (`Anywhere on tailscale0`,
  `ALLOW IN from 192.168.1.0/24`, or `192.168.1.0/24/udp` from
  `ufw deny proto udp from 192.168.1.0/24`) count, for the protocol they name
  or both.
- Logged rules (`(log)`, `(log-all)`) count like any other. Application
  profile rules (`47820/udp (Computer Link)`) count by the ports ufw shows for
  them.
- Over Tailscale, only rules for every Tailscale address decide: an allow or
  deny from `Anywhere` or from a subnet that holds all of `100.64.0.0/10`. An
  allow only from some Tailscale addresses (one device's `100.x.y.z`, for
  example) doesn't count, so **Set up** offers the Tailscale rule. A deny for
  some Tailscale addresses above a broad allow is a choice about those devices,
  so the check still counts Tailscale as allowed.
- From a LAN subnet, a rule that allows the port from part of the subnet
  counts, unless a deny above it covers that part.
- A rule that isn't limited to an interface counts for Tailscale and the LAN.
  A rule limited to `tailscale0` counts only for Tailscale. An allow rule
  limited to another interface doesn't count for the LAN, because the check
  can't tell which interface a subnet is on, but a deny rule there does.
- IPv6 (`(v6)`) rules, outgoing rules and routed rules don't count.
- An allow rule for one destination address of this computer counts for the
  LAN address it names. For Tailscale it doesn't, because the check doesn't
  know this computer's Tailscale address, so **Set up** may offer a rule even
  though yours already works. Allow rules limited to a source port don't count.

When the check can't tell whether a rule applies, it reports the traffic as
blocked rather than allowed. A `DENY` or `REJECT` row it can't read counts as
blocking everything, and an `ALLOW` or `LIMIT` row it can't read doesn't
count.

## Build

Install Rust from [rustup.rs](https://rustup.rs), then GStreamer for your OS.

**Linux (Ubuntu/Debian)**

```sh
sudo apt install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libgstreamer-plugins-bad1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-gl gstreamer1.0-x gstreamer1.0-pulseaudio libudev-dev
cargo build --release
```

The background desktop host uses a signed-in X11 desktop session. NVIDIA
hardware encoding comes from `gstreamer1.0-plugins-bad` with the proprietary
driver.

**Windows** (untested): **Setup Computer Link.cmd** does all of this for you.
By hand: install the GStreamer MSVC 64-bit runtime and
development packages (1.26 or newer) from gstreamer.freedesktop.org, add
`C:\gstreamer\1.0\msvc_x86_64\bin` to `PATH`, set `PKG_CONFIG_PATH` to
`C:\gstreamer\1.0\msvc_x86_64\lib\pkgconfig`, install `pkg-config`, then
`cargo build --release`. Allow `computer-link.exe` through Windows Firewall when asked.

**macOS**: `brew install gstreamer pkg-config`, then `cargo build --release`
on your Mac to build for its architecture. Open the launcher with
`./target/release/computer-link gui`. The viewer has been tested on Apple
Silicon with VideoToolbox H.264 decoding. Only Macs that share their own desktop
need Screen Recording and Accessibility permissions. Desktop audio uses ScreenCaptureKit on macOS 13 and later. Grant Screen &
System Audio Recording permission. Older systems can use an installed loopback device.

### Bundle plugins

`cl bundle-plugins <new-directory>` stages the detected GStreamer plugins,
the current executable and a launcher. Run the staged `cl benchmark` (Windows
`cl.cmd benchmark`) with a matching runtime installed. See the
[bundling instructions](../README.md#bundle-gstreamer-plugins).

## Tests

```sh
cargo test
```

The optional phone panel checks use simulated computers and make no requests
to your hosts. With Node.js 22 or later, the `playwright` package and its
Chromium browser installed, run `node --test tests/phone_panel.cjs`. Set
`BROWSER=webkit` to run the same checks with Playwright’s WebKit browser.

Release builds are incremental too: after the first `--release` build, a small
edit recompiles only what it changed. If a build fails while linking (`linking with`),
run `cargo clean --release -p computer-link` and build again.

To check how coding agents get on with the MCP tools and `cl run`, see
[`evals/README.md`](../evals/README.md) (Windows only).

To measure what building costs, the way updates build it, run
`scripts/bench-build.sh [FROM] [TO]` (Git Bash on Windows). It builds FROM with
the `release-update` profile in a private checkout under `target/bench`, moves
that checkout to TO and builds again, which is what an update from FROM to TO
pays, and prints the times, the program's size and the release test times as
one JSON line. FROM and TO default to `HEAD~1` and `HEAD`.

To check that the Linux viewer draws statistics in the video borders and
passes mouse input through, run:

```sh
xvfb-run -a -s '-screen 0 1280x800x24' cargo test --lib renders_stats_in_x11_video_bars -- --ignored
```

To check that Linux screen capture never grabs the X server and draws the
pointer only when asked, run:

```sh
cargo test --lib screen::xvfb -- --ignored --test-threads=1
```

To check Choose Monitor on a real X server without touching your own screen, start one nobody is looking at, with Xorg's `dummy`
driver and `VideoRam 256000`, then run the test with its own data folder:

```sh
/usr/lib/xorg/Xorg :97 -config dummy.conf -noreset -novtswitch -sharevts &
DISPLAY=:97 XDG_DATA_HOME=$(mktemp -d) COMPUTER_LINK_SPARE_X=1 \
  cargo test --lib on_a_spare_x_server -- --ignored
```

To check that Windows accepts every set of the connected displays Choose
Monitor could turn on, run this on a Windows computer with more than one
display, whether or not they are on. It asks Windows without changing anything:

```sh
cargo test --lib windows_accepts_every_set_of_displays -- --ignored --nocapture
```

To exercise desktop sessions end to end, start hosting on a second computer
with an X11 desktop, then run:

```sh
COMPUTER_LINK_SMOKE_ADDR=100.x.y.z:47820 cargo test desktop_sessions -- --ignored
```

Run `desktop_unavailable` as the test filter against a host without an
accessible X11 display to check that it refuses desktop requests.

## License

Computer Link is licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
