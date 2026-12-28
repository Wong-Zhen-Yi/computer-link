# Design

## Goal

A remote desktop app for work, gaming and video watching between my own computers
over Tailscale or the LAN. Hosts: Linux, Windows and macOS. A fresh codebase
with its own streaming pipeline, built on standard libraries.

Out of scope: connections over the public internet, our own relay or NAT
traversal, support sessions for other people, and native phone or tablet apps.

## Status

| Milestone | State |
| --- | --- |
| 1. Picture: capture, encode, QUIC, display | Done on Linux X11 |
| 2. Control: keyboard, mouse, device list, tailnet identity check | Done on Linux X11 |
| 3. Sound and desktop presets | Done on Linux |
| 4. Windows host and client | Implemented, including background hosting with a tray icon; experimental and untested |
| 5. macOS host and client | Full macOS hosting support: LaunchAgent background host (`ProcessType=Interactive`), phone power agent, `cl config` / `cl uninstall`, Chrome companion, VideoToolbox encode/decode, CoreGraphics input, Mach CPU load, `pmset`/`osascript` power controls, ScreenCaptureKit desktop audio on macOS 13+. Runtime verification on physical Mac hardware pending |
| 6. Clipboard, file transfer, controllers, Wayland | Desktop text clipboard sync, viewer-to-host file transfer, one-way folder sync (push and pull), and Game-mode controller forwarding with rumble implemented (Linux/Windows hosts; Linux/Windows/macOS viewers). Wayland pending |
| App window (launcher GUI) | Done on Linux X11 |
| Background hosting | Implemented for Linux X11, with two-device verification pending |

Linux X11 is the primary, tested platform (Ryzen 5 5600, RTX 3060, XFCE on
X11), including sessions to itself through its Tailscale address and a host
on a virtual display for input tests. The macOS viewer has been tested on
Apple Silicon with a Linux host. macOS hosting is experimental and only
partly tested. The Windows host and client are experimental and untested.

## Code

| File | Purpose |
| --- | --- |
| `src/lib.rs` | Launcher and CLI commands. `src/main.rs` (the `computer-link` program) only calls it |
| `src/launcher.rs`, `src/terminal.rs` | Single-instance launcher, `cl restart` and the restart-if-idle of a plain `cl`, and adding the `cl` terminal command when the launcher opens |
| `src/update.rs`, `build.rs` | Updating from GitHub before a plain `cl` opens the launcher, `cl update`, and the launcher's Check for updates; `cl config` after each install; `Program`, which the launcher and background host watch to restart onto a new install |
| `src/gui.rs` | Launcher state: device probing, host control, outgoing session processes and settings changes |
| `src/client/system_keys.rs` | Taking the viewer's own system shortcuts (Alt+Tab, the Windows key, Cmd+Tab) for the host: the `--system-keys` policy and `Ctrl+Alt+K` toggle, plus a `WH_KEYBOARD_LL` hook on Windows, `XGrabKeyboard` on winit's Xlib display on Linux X11, and a session `CGEventTap` on macOS |
| `src/client/fullscreen_bar.rs` | The floating **Exit fullscreen** / **Send Alt+Tab** bar for uncaptured fullscreen sessions |
| `src/client/stats_border.rs`, `src/client/stats_hud.rs` | Displays live streaming statistics in the Linux viewer's right video border when pillarbox space exists, plus a cross-platform `Ctrl+Alt+S` toggleable input-transparent stats HUD (reusing `fullscreen_bar::OverlaySurface` on Linux X11, Windows Win32, and macOS AppKit) |
| `src/gui/terminal.rs` | The Terminal pane and its interactive OpenSSH process |
| `src/gui/` | Launcher window: layout, the device list and its keyboard navigation, outgoing sessions in the sidebar gap under that list, the narrow window's filter + Device menu (grouped like the sidebar, closed value shows hosting state, **This computer** hosting controls under an open heading) and the activity bar's error headlines (`view.rs`), the Screen card with **Preview**, **Transfers**, **Choose Monitor**, **Agents**, and **Renders** (`screen.rs`, `choose_monitor.rs`, `agents.rs`, `renders.rs`; Preview is the live JPEG, Choose Monitor shows the host's display layout—click a numbered panel or its row label to set capture, same store as the connection-row Monitor combo—plus on/off, resolution, Hz, presets, Identify, Keep/Undo chrome, and pauses the preview; this machine is listed under **READY** with peers and runs topology commands locally via `displays::report` when selected), the selection-first Transfers tab (`transfers.rs`: combined drop area and pickers, staged file list, destination bar with **Choose folder…** remote folder picker modal, **Default** reset, inline progress with Retry on failed sends, activity and a local receive folder row), two-pane file browser (`files/`), Host settings modal (`dialogs.rs`), Check for updates (`updates.rs`; **Update to** the new commit, quiet automatic up-to-date checks), colours and fonts (`theme.rs`, which the Chrome extension's `popup.css` copies), painted controls and icons, and the dialog frame and title row every dialog shares (`widgets.rs`); connection-card primary is **Connect** / **Show** / **Take over** |
| `src/display_topology/` | Choose Monitor topology (Monitor Chooser port): state/commands on Windows, Linux, and macOS; preset store + Monitor Chooser XML import (Windows); countdown helper; `cl monitors status|refresh|identify|keep|revert`; `Request::Displays` / `Reply::DisplayState`; probe `choose_monitor` capability. `engine.rs` holds the Keep/Undo, preset and wake rules once; its `Desktop` trait is the seam, with adapters in `windows/` (CCD), `linux.rs` (RandR), `read_only.rs` (macOS) and an in-memory one in its tests. Windows and Linux apply selection, modes, drag-to-arrange (`DisplayCommand::Arrange`, modes/Hz unchanged), remembered layout (saved on Keep; `order.rs` holds preset places, kept in the preset file and not sent to viewers, and the Linux store, which `background-host --login` puts back at a new sign-in), and 5s/15s Keep/Undo (`mutable=true`; the host's timer thread is parked unless a countdown or wake restore is running, and the launcher counts down on its own clock and polls `Status` every 5 s); Windows also has Identify overlays and wake restore, and turns a display on without its remembered place if Windows refuses the two together. macOS stays read-only (`mutable=false`) with Identify/Open display settings |
| `src/randr.rs` | Linux: the one reader of the X server's outputs (monitors, modes, EDIDs), used by capture and Choose Monitor, and the native RandR layout writer in `src/randr/change.rs` |
| `src/budget.rs` | What a laptop on battery or with a slow screen does less of: automatic updates wait for mains power, background builds use half the cores, and Auto FPS asks for 60 |
| `src/monitors.rs` | `cl monitors list` / MCP `list_monitors`: local `displays::report` or remote Tailscale probe; clap nests topology (`status`/`refresh`/`identify`/`keep`/`revert`) |
| `src/hosting/`, `src/settings.rs` | Background host supervision, shared local control codec (`control.rs`), OS backends (`linux.rs`, `macos.rs`, `windows.rs`), startup registration, and shared settings. macOS uses per-user Aqua LaunchAgents (`com.computer-link.host` with `ProcessType=Interactive` and `TAILSCALE_BE_CLI=1`, `com.computer-link.power`), a stable install under Application Support, short-path control sockets under `/tmp/computer-link-<uid>`, and persistent advisory locks under Application Support `run/` so macOS's 3-day `/tmp` cleaner cannot unlink live locks |
| `src/input_helper/` | Windows: the elevated helper (`main.rs`, its own program), the pipe format (`wire.rs`), and the host's side with its install and remove scripts (`windows.rs`) |
| `src/hosting/windows.rs`, `src/tray.rs` | Windows background hosting: Run-key startup (Task Manager's Startup apps), named-pipe control, a job object for the managed host, and the tray icon (Open / Stop, Choose Monitor presets + Ctrl+Shift+M, resume-from-sleep wake restore) |
| `src/tailnet.rs`, `src/net.rs`, `src/peer.rs` | Tailscale identity, CLI calls (`status`, `whois`, `debug prefs`, `up`/`down`/`set`/`login`, serialized only on macOS, where the CLI rejects concurrent calls), the host's `whois` cache (`Authorized`), QUIC transport (`net`), and shared peer connection opening (`peer`: `auto`/`lan`/`tailscale` route fallback, multipath lanes, link labeling, traffic profile sizing, and one-shot Tailscale RPC) |
| `src/gui/tailscale.rs` | Launcher dialog (opened from the header Tailscale chip or gear menu) that reads Tailscale status and preferences and applies changes through the Tailscale CLI on Linux, Windows and macOS (with Linux `sudo -A` askpass fallback when needed) |
| `src/traffic.rs` | Counting the bytes every QUIC socket sends to and receives from each address, sharing each process's totals, and working out which Ethernet or Wi-Fi link they went over |
| `src/config.rs` | `cl config`: the shared check flow and per-OS setup. On Linux the firewall step reads `ufw status verbose` once, and one pure function (`linux::verdicts`) turns it, the port and the LAN addresses into three verdicts: UDP on Tailscale, TCP on Tailscale (phone power) and the LAN subnets ufw doesn't let UDP in from. It reads the default incoming policy and the IPv4 incoming rules in order (allow, limit, deny, reject; ports, lists and ranges; protocol, also on a port-less address such as `192.168.1.0/24/udp`; interface; destination; source; logged and application-profile rows by their ports), and the first matching rule decides. Over Tailscale only rules covering the whole Tailscale range decide, so an allow from one Tailscale device doesn't count and a deny for some devices above a broad allow doesn't block. From a LAN subnet, traffic counts as let in when some of the subnet is, so a narrower rule is respected rather than widened. When it can't tell whether a rule applies, an allow doesn't count and a deny does, and a deny row it can't read blocks everything |
| `src/lan.rs` | LAN addresses, connection routes and one-time session tickets |
| `src/lan/saved.rs` | Saved LAN pairings: the host's lasting certificate and issued LAN keys, and the viewer's saved hosts, so the LAN works without Tailscale |
| `src/power.rs`, `src/gui/power.rs` | Power requests, Wake-on-LAN broadcasts, and the launcher's per-device controls, including the **Wake** button that replaces **Connect** for an offline device with a saved MAC address, and the Power dialog's watch on the device list for the computer coming online or going offline afterwards |
| `src/gui/internet_sharing.rs`, `src/gui/internet_sharing/{linux,windows}.rs` | Launcher toggle that shares internet on a dedicated Ethernet port. Linux: reads and manages a persistent NetworkManager shared IPv4 profile per port through `nmcli`. NetworkManager provides DHCP, DNS and NAT and autoconnects after reboot, and turning sharing off deletes the profile. Windows: Internet Connection Sharing through the `HNetCfg.HNetShare` COM object in an elevated PowerShell. The uplink is the adapter with the lowest-metric IPv4 default route (not Tailscale). It sets `EnableRebootPersistConnection` and starts the SharedAccess service automatically. Status is read without elevation: a port is shared when its saved TCP/IP settings hold the ICS scope address. Both refuse only the port that carries the preferred non-VPN IPv4 default route, so a port with a backup gateway can still be shared. On Linux the dialog warns when ufw is on with its default forward policy, which drops the shared traffic. |
| `src/phone/desktop.rs`, `web/power/desktop.*` | A computer's desktop in a phone's browser: joins the host as a viewer and passes its H.264 and Opus on over WebRTC |
| `src/phone.rs`, `src/phone/status.rs`, `src/gui/phone.rs`, `web/power/` | Tailscale HTTP phone controller (whois same-owner auth): a page per computer to swipe between, for iPhone and iPad; selected-computer status (Probe + Load + displays) |
| `src/proto.rs`, `src/profile.rs` | Wire framing and remote mode policies (`Work`, `Game`, hidden `Video`): encoder tier and bitrate bounds, pacer thresholds, transport send window, viewer reorder grace, and playback policy |
| `src/routes.rs` | The "Connect over" choice for each other computer (`routes.json`, shared by the launcher and the host process), swapped with that computer on every launcher probe (`RouteNote`) so both keep the newer one |
| `src/media.rs`, `src/host/`, `src/client.rs` | Desktop capture, audio, input (`host/input.rs`), clipboard (`host/clipboard.rs`), update propagation (`host/updates.rs`), GUI launch (`host/launch.rs`), and playback, including the viewer's contrast and color on an OpenGL sink |
| `src/microphone.rs` | Optional viewer microphone capture, session control, Opus datagrams and virtual input on the host |
| `src/gamepad.rs`, `src/gamepad/{linux,windows,macos}.rs` | Game-mode controller capture on the viewer (`GameController.framework` + `CoreHaptics` on macOS, `gilrs` on Linux/Windows; up to 4 slots, loopback filtering, rumble playback) and host virtual Xbox 360 emulation (Linux `/dev/uinput` with `EV_FF` rumble, Windows USB/IP with interrupt reports or ViGEmBus with rumble notifications; macOS host reports unsupported) |
| `src/pacer.rs` | Video latency and bandwidth-utilization policy, with no I/O: the host's `Pacer` (frame sending, stale-frame cancellation, keyframe requests, goodput + BBR-guided adaptive bitrate, app-limited gating) and the viewer's `Receiver` (which frames reach the decoder, queueing delay for `Feedback`). Its tests drive both over a simulated link |
| `src/framelink.rs` | Desktop video on the wire: a QUIC stream per frame that the host can cancel, the pointer-shape stream, and the viewer's feedback datagrams |
| `src/performance.rs` | Local viewer performance log |
| `src/tailscale_log.rs` | Shared `tailscale-cli.jsonl` diagnostic log of every Tailscale CLI call, across processes |
| `src/telemetry.rs`, `src/telemetry/{host,viewer}.rs` | Shared latency distribution percentiles (`StageDistribution`), sliding-minimum clock tracker (`SlidingMin`), host-side video timing (`HostTiming` plus `Pacer` adaptation diagnostics in 5-second `host timing:` logs), and viewer-side streaming telemetry (`ViewerTelemetry`: per-stage tails, reorder waits, drop/skip counts, audio PLC/trims, and QUIC path deltas) |
| `src/cursor.rs` | The host's pointer shape (XFIXES on X11, polled `GetCursorInfo` on Windows), sent to a viewer that draws the pointer itself; a hidden pointer is an all-transparent shape |
| `src/screen.rs` | Linux: `clxshmsrc`, the GStreamer element that captures the X11 screen for sessions and previews through a zero-copy MIT-SHM buffer ring without grabbing the X server (which held up games on the host). It tracks root resizes via `StructureNotify` and caches cursor images via XFIXES notifications so steady-state capture avoids per-frame geometry and cursor-image round trips. `capture-width` and `capture-height` copy one monitor instead of the whole root window. `media` falls back to `ximagesrc` on displays without MIT-SHM or a 32-bit BGRx screen |
| `src/displays.rs` | The host's monitors (`XRandR` on Linux, `EnumDisplayMonitors` on Windows with active CCD paths when that list is empty, `CGDisplay` on macOS). A probe's `HostDisplays` extension lists them. A session or preview `DisplayChoice` picks one; the pointer is mapped into that screen |
| `src/seat.rs` | Linux: for a desktop session, brings a desktop that a screen locker switched away from back on screen through logind (`loginctl activate`), only when the seat shows a greeter or lock-screen session, and locks it again when the session ends. An `unlocked-session` marker in the control folder lets the supervisor (when its child exits) or the next host (at startup) lock it after a crash |
| `src/preview.rs` | The screen preview: the host's one-JPEG-a-second capture (`Request::Preview`, `LanPreview`) and the launcher's viewer, which reconnects, idles while hidden and scales pictures to fit. A capture that fails is refused without another try for 15 s, doubling to a minute (`Rests`), so a launcher left open on a locked computer doesn't keep starting captures there |
| `src/load.rs` | The selected host's hardware (`Request::Load`, `LanLoad`): `HostLoad` plus trailing `HostHardware`, `HostActivity`, `HostFans`, `HostActivityPrecision`, and `HostJobs` extensions every two seconds while the launcher watches a Ready or Busy host. While a desktop session holds the slot, NVML and Activity values repeat for up to ten seconds; the other fields are measured every sample |
| `src/hardware.rs`, `src/hardware/` | Host-side sampling behind that feed: CPU usage, clock, load and temperature, NVIDIA and AMD GPUs, memory, mounted disks and drive temperature, physical-adapter throughput, and power (battery discharge, or a whole-PC wall estimate from RAPL/GPU sensors). Busy processes are sampled beside it (`src/activity.rs`, using `NtQuerySystemInformation` on Windows so Session 0 / elevated jobs are visible, plus `~/.local/share/Alterra/active-jobs/*.json` for named jobs and cooperative cancel files). `set_session_active` is set for the desktop slot; `Sampler` then reuses the last NVML and process lists for ten seconds. |
| `src/gui/hardware.rs` | The hardware column on the right of a wide launcher window, showing the selected computer |
| `src/clipboard.rs` | Plain-text clipboard polling and exchange for native desktop sessions |
| `src/sync/` | Folder mirroring, 1-to-1 folder sync, and single-item get/send (`cl sync`, `cl get`, MCP `sync_folder`, launcher two-pane browser): `scan.rs` (local scan and diff plan), `server.rs` (host `SyncOp` RPC), `peer.rs` (QUIC `Peer`/`Remote` plus `SyncPeer` seam), `engine.rs` (`pass`, `verify_push`, `once`, `run`), and `audit.rs` (hash cache, baseline, mirror, merge) |
| `src/gui/setup.rs` | The Setup dialog (gear menu): runs `cl config --check`, `cl config --yes --keep-host` and `cl uninstall --yes` as child processes and shows their output by item, and the `askpass` window `sudo` asks through (`SUDO_ASKPASS` points at a temporary script that runs `computer-link askpass`; the child runs in its own session so `sudo` has no terminal) |
| `src/gui/files/` | Split file browser (`mod.rs` core state and `TwoPaneBrowser`, `sync_panel.rs` self-contained `FolderSyncState` and 1-to-1 sync dialog, `view.rs` pane/row/queue rendering). On Windows, `transfer::list_dir` takes the size and date of ordinary non-empty files from the folder listing instead of opening each one, so a file that is open and growing can show its earlier size |
| `src/gui/agents.rs` | The Screen card's **Agents** view: coding agents running `cl mcp` on the selected computer, whether Claude Code and Codex are registered (this computer only), and the tool calls that come from or go to it. See [Agent activity](#agent-activity) |
| `src/gui/renders.rs` | The Screen card's **Renders** view: compute pool jobs (running, queued, recent, lazy logs, cancel), pool-wide load-guard overview (`Request::PoolGuard`), detected non-pool render/encode/build/compute processes, and a bounded-memory browser for rendered images, 3D objects, and videos (at most 12 lazily decoded 160×100 thumbnails released whenever leaving the tab) |
| `src/gui/task.rs` | Shared `BgTask<T>` one-shot background task runner (`spawn`, `spawn_blocking`, `spawn_thread`, `poll_state`) with automatic egui repaint wakeups |
| `src/gui/stopping.rs` | Session processes told to stop: a background thread gives a viewer two seconds to say goodbye, then forces it, so the window never waits; closing the launcher waits for all of them together |
| `src/gui/backups.rs` | Scheduled backups in the launcher: the saved list (`backups.json`), when each is due, running them with `sync::once`, and the Backups card |
| `src/transfer.rs` | Sending files to a host's received-files folder or a folder the sender picks, over the LAN or Tailscale (`cl send`, drops on the session window or launcher), resuming interrupted large files, and listing a host's folders |
| `src/mcp/log.rs` | `mcp-commands.jsonl`, the log of everything agents send to `cl mcp`, `cl mcp log`, which prints it, and `activity`, which turns its tail into `proto::AgentActivity` for the launcher's Agents view |
| `src/pool/`, `scripts/render-offload/` | `cl pool`: one command on the best computer, behind shared locks and the load guard (`exec.rs`, `jobs.rs`, `guard.rs`, `dag.rs`), and the Python worker and `render-offload` command that run jobs on remote workers. See "Compute pool jobs" |
| `src/computer_use.rs` | `cl computer-use` and the MCP `computer_use_*` tools: one app at a time through Freefall, with the agent as its planner model (`relay`), on this computer (`Desk`) or a host (`Remote`, `serve`) |
| `src/mcp.rs`, `src/mcp/launch.rs`, `src/agents.rs` | `cl mcp`, the MCP server for coding agents (JSON-RPC over stdio: devices, file sending, `launch_app`, sessions, launcher), and registering it with Claude Code and Codex from `cl config` |

## Stack

| Part | Choice |
| --- | --- |
| Media | GStreamer (`gstreamer-rs`), H.264 video, Opus audio |
| Transport | QUIC (`quinn`) |
| Client window | `winit`; GStreamer draws into it through `VideoOverlay` |
| Launcher | `eframe`/`egui` (glow renderer); runs outgoing sessions as child processes |
| Input injection | Direct OS injection (`x11rb` XTEST, Win32 `SendInput`, through an elevated helper when installed, CoreGraphics `CGEvent`); game controllers via `GameController.framework` (macOS viewer) / `gilrs` (Linux/Windows viewers) and `/dev/uinput` / USB/IP or ViGEmBus (host) |
| Discovery | `tailscale status`, then a probe of the app's port |

The `bundle-plugins` command resolves the platform's pipeline element
factories through the GStreamer registry. It stages one copy per plugin,
records names, versions, licenses and hashes, and limits discovery in the
generated launcher. The shared runtime and vendor libraries stay external.

On macOS 13+, `src/media/desktop_audio.m` feeds stereo 48 kHz float PCM
from an audio-only ScreenCaptureKit output into a bounded appsrc. The
stream excludes the current process. An explicit Core Audio device
override takes precedence. Older systems auto-select only known loopbacks.

The X11 layout writer validates output modes, rotations, controller
assignments and framebuffer bounds before changing the display. It keeps
the original configuration for rollback if any RandR operation fails.

The optional Linux fan setup in `scripts/setup-hwmon.sh` pins nct6687d to
`834ff3a184ee29c505976fd783ce4cd01ec85a51`. It stages the module source,
Kbuild, Makefile and DKMS configuration. Installation replaces any
nct6687d/1 build for all kernels, enables DKMS autoinstall and blacklists
nct6683. The PWM rule gives the installing UID ownership of the matching
fan controls. The pinned driver reserves the I/O region before probing,
enables monitoring and writes voltage configuration registers during
initialization. It bounds the PWM duty value to 0 through 255 and saves
the prior fan configuration before manual control. The installer leaves
the module's force, manual and MSI brute-force options off. Recheck these
paths and the build instructions before updating the pin.

Per-platform pipelines (`src/media.rs`):

| | Linux (X11) | Windows | macOS |
| --- | --- | --- | --- |
| Screen | `clxshmsrc` (`src/screen.rs`) | `d3d11screencapturesrc` | `avfvideosrc` |
| Encode | NVENC, VA-API, QSV, x264 | NVENC, AMF, QSV, MF, x264 | VideoToolbox, x264 |
| Desktop sound | PulseAudio/PipeWire monitor | WASAPI loopback | ScreenCaptureKit on macOS 13+, loopback on older hosts |
| Viewer microphone | PulseAudio/PipeWire | WASAPI input | CoreAudio input |
| Host microphone | PipeWire virtual source | Local USB/IP microphone via usbip-win2 | Core Audio HAL plug-in |
| Decode | NVDEC, VA-API, libav | D3D11, NVDEC, libav | VideoToolbox, libav |
| Display | `glimagesink` | `d3d11videosink` | `glimagesink` |

The host tries available encoders after accepting a desktop request. Encoder
fallback shares the startup deadline so the host can reply within the client's
15-second window. When falling back to OpenH264, the host converts frames to
I420, the format required by that encoder. On macOS the capture source is
asked for NV12 and square pixels: left alone it picks UYVY, which costs a CPU
conversion of every Retina frame, and reports a pixel aspect ratio that breaks
scaling. VideoToolbox encoders (`vtenc_h264_hw`, `vtenc_h264`) also negotiate
`profile=baseline` because Apple VideoToolbox leaves `max_num_reorder_frames`
unset in Main/High SPS VUI even with `allow-frame-reordering=false`, which
otherwise makes `vtdec_hw` and strict H.264 decoders buffer 4–5 frames
(67–85 ms at 60 fps). The 1 fps preview asks the source for 1 fps instead of
dropping frames after capture.

Windows hosts request 1 ms timer resolution while serving a desktop session.
With coarser wakeups the D3D11 source can miss a 60 fps deadline, then send
several frames close together. The viewer's one-frame queue can discard
decoded pictures in those bursts. The timer guard spans media startup and
teardown and releases the request even on error. A declined request leaves
capture unchanged. Idle hosting and previews do not request a finer timer.
This can increase power use during streaming. On an idle Windows desktop,
run `cargo test sixty_fps_capture_avoids_coarse_timer_bursts -- --ignored --nocapture`
to sample capture intervals without recording screen contents.

## Connection

- The host listens on every IPv4 address. It authorizes connections from
  Tailscale addresses using the local Tailscale service. A connection from a
  private or link-local address must redeem a ticket: an authorized viewer
  first asks over Tailscale (`LanPair`) and receives the host's LAN addresses
  (ordered wired Ethernet first, Wi-Fi next, virtual adapters last),
  its TLS certificate, a short-lived single-use ticket, and a trailing
  `LanMedia` extension identifying which host addresses are wired Ethernet vs
  Wi-Fi (older hosts omit it). The viewer ranks every shared-subnet `(local,
  remote)` pair by physical medium (`lan::routes_ranked`, wired Ethernet ahead
  of Wi-Fi and virtual adapters last), binds to each local address, verifies
  the host's certificate, and redeems the ticket (`LanSession`) on the highest-
  priority LAN connection (then lowest round-trip time) among those that answer
  within 250 ms of the first (`client::quickest_ranked`), returning immediately
  in single-path mode when a top-tier wired Ethernet path answers first so a
  wired LAN always beats Wi-Fi. The other connections are closed. SSH
  commands (`cl run` / `run_command`) probe ranked saved LAN candidates
  concurrently with the same wired-Ethernet preference. Other addresses are
  refused. In `auto` mode the
  viewer falls back to an ordinary Tailscale session when no LAN path works.
  For a direct LAN desktop session or preview, the viewer checks the
  winning endpoint's bound address to label its interface **Wi-Fi** or
  **Ethernet**. The launcher shows **Local network** if the interface type
  is unknown.
- Admission happens before any handshake work (`host::Source`). A
  connection from neither a Tailscale nor a LAN address is refused at once.
  A LAN source that hasn't proved its address gets a QUIC Retry, so a forged
  source address never holds a handshake slot. Tailscale and LAN sources
  draw from separate handshake pools (8 and 4 at once), so LAN traffic
  can't crowd out Tailscale viewers. A connection holds its slot until its
  `Hello` arrives: 5 s for a Tailscale source, 3 s for a LAN source.
- The `LanPair` reply carries a `LanAccess` extension with a long-lived LAN
  key for the viewer's device and a `LanMedia` extension classifying wired vs
  Wi-Fi addresses (older viewers ignore extensions they don't know). The viewer
  saves the key with the host's addresses, wired/Wi-Fi media lists, certificate
  and an `enabled` toggle (`lan::saved`, defaulting to `true`). `Route::Auto`
  is the default, preferring local wired Ethernet, then Wi-Fi on a shared
  subnet, over Tailscale. When a saved pairing exists, `open_lan_paths` tries
  it alone for 250 ms (`LAN_HEAD_START`), or until it fails, without touching
  Tailscale — unless this computer has a wired Ethernet link up while the saved
  pairing only knows a non-wired route, in which case it refreshes pairing over
  Tailscale (throttled per peer and local Ethernet IP set) so a newly connected
  cable is discovered immediately instead of staying on Wi-Fi. If the saved
  address hasn't answered by then (for example, after a DHCP IP change), it
  also pairs over Tailscale while
  the saved attempt goes on, and keeps whichever LAN connection opens first
  (`race_lan`). Dropping the other attempt closes it. If the fresh pairing shows
  that the host no longer has the saved address or certificate, the saved attempt
  isn't waited for. Once the host has been asked to pair, the viewer always
  receives and saves the answer, even when the saved attempt wins, because the
  host replaces its oldest key each time. The Tailscale session itself isn't
  raced: it starts only after both LAN attempts fail. If pairing got no answer
  from the host's Tailscale address (`NoAnswer`), `peer` reports that instead of
  dialing the same address again. Connections that succeed over Tailscale
  also opportunistically save or refresh the LAN pairing in the background
  (preserving a user's disabled toggle), and choosing **Local Wi-Fi (no
  Tailscale)** under **Connect over** pairs immediately over Tailscale and
  enables the saved local pairing, while choosing **Tailscale only** disables
  it so Tailscale is required again. When Tailscale can't
  reach the host (Tailscale isn't running, doesn't list the host, or says it is
  offline), even `Route::Tailscale` falls back to an enabled saved pairing: the
  viewer pins the saved certificate and presents the key in the `ticket` field
  of `LanSession`, `LanFiles`, `LanSync`, `LanPreview`, or `LanLoad`. The host
  accepts either a live ticket or a key it issued, and answers `LanProbe { key }`
  so the launcher and `cl devices` can see such a host. The host keeps its
  certificate and key hashes in `lan-host.json`, so saved pairings survive
  restarts. Keys are filed under the device's stable Tailscale node ID
  (`StableID` from `whois`, `ID` in `tailscale status`). Pairing again replaces
  a device's older keys (four are kept, for programs pairing at once), and a
  different Tailscale user on the host clears them. While Tailscale is up,
  `follow_tailscale` calls `HostKeys::revoke_departed` once a minute, which
  drops the keys of devices that are no longer the host user's own untagged
  devices. Keys saved before node IDs were recorded are matched by device name.
- The route (`auto`, `lan`, `local-wifi`, `tailscale`) is chosen per pair of
  computers and shared between them (`routes`), mapping `local-wifi` to `lan`
  in `RouteNote` on the wire so older peers decode following probe extensions.
  Each computer keeps its choice for every
  other computer in `routes.json`, keyed by the peer's lower-cased short name,
  with the time it was made. The launcher's device probe (`Probe` or
  `LanProbe`) appends `Viewer` and then `RouteNote` with its choice for that
  host. The host merges it with the one it holds for the viewer, named by
  `whois` or by the LAN key, and answers `Reply::Info` with `HostBuild` and
  then `RouteNote` holding the newer one, which the viewer saves too. After the
  remote-update flag, the reply carries `HostDisplays`: each connected monitor's
  name, origin, size and whether it is primary, plus `whole` when one capture
  can include every screen (Linux), then a retired flag that is
  always false, then a Choose Monitor topology capability flag (false when missing). The host
  process and the launcher share the file under `routes.lock`, and the
  launcher re-reads the selected device's choice every two seconds, so a
  choice made on either computer reaches the other within a refresh as long as
  one of them is hosting. Other probes (`client::locate`, the tests) send no
  note and ignore the answer.
- The host's endpoint doesn't depend on Tailscale. It listens on the LAN
  without a Tailscale identity (Tailscale addresses are then refused) and
  follows identity changes in place, so Tailscale dropping out doesn't end a
  LAN session. Only a different Tailscale user signing in restarts the
  endpoint, ending the previous user's connections.
- The client opens a control stream and sends `Hello` with the profile and a
  `proto::Viewer { max_fps }` extension. `media::viewer_fps` fills that from
  the decoder, profile, and `FpsPreference` (`Auto` / `60` / `120`, launcher
  FPS control and `--fps`). Auto keeps the old rule: a Game viewer with a
  hardware decoder asks for 120 fps (`media::LAN_GAME_FPS`); software
  decoders and Work stay at 60. Preference 60 always asks for 60; preference
  120 asks for 120 when the decoder is hardware. The host captures that fast
  only for Game on a wired LAN with a hardware encoder (`media::session_fps`);
  software codecs, Wi-Fi, Tailscale, and Work stay at 60. If 120 fps capture
  does not produce a frame quickly, that encoder is retried at 60. The field
  already carried the request, so this did not change the protocol. The host
  starts capture, then replies with the screen size, encoder and whether audio
  is on. The same hello ends with `DisplayChoice`. `None` (what older viewers
  send) captures the whole X screen, or the capture element's default monitor
  on Windows and macOS. `Some(index)` captures that monitor from `HostDisplays`
  and maps the pointer into it. The launcher's screen preview sends the same
  choice, so the picture matches the session. An index that isn't in the layout
  is still given to the capture element; on Linux, with no rectangle to copy,
  that falls back to the whole screen.
- After accepting the session, the host offers clipboard sync on the control
  stream. An interactive viewer that supports it opts in and both sides exchange
  length-prefixed plain text on that stream. Each side takes a local baseline
  before publishing changes. Each viewer observes local changes and publishes
  the latest local copy when its window has keyboard focus. Once queued for
  transmission, a copy survives a focus change. Inbound copies apply
  regardless of focus. Separate Computer Link processes share a lock and a
  fingerprint of the last remote clipboard write so viewers skip remote text
  when choosing which local copies to send. The host orders concurrent updates.
  Older builds can still connect using the original handshake.
- Always-on background clipboard sync: each running host also watches local
  plain-text clipboard changes via `clipboard::Watcher` (about once a second)
  and pushes new local copies (up to 63 KiB) to the user's other online
  hosting devices over Tailscale (`Request::Clipboard`) or saved LAN pairings
  (`Request::LanClipboard`). Receiving hosts verify ownership, check
  `Settings::clipboard_sync`, apply the text through the shared origin lock so
  it is never re-broadcast, and answer `Reply::Clipboard`. Interactive desktop
  sessions still poll the clipboard every 150 ms.
- Video: every H.264 access unit goes on its own reliable QUIC uni stream
  (`framelink`). Each stream the host opens starts with a kind byte (0 video,
  1 pointer shapes, 2 gamepad rumble). A video stream then carries the frame's id (the encoder's
  sequence number, 8 bytes) and one `proto::VideoFrame`. The host opens the
  streams in frame order and turns off Quinn's round-robin between streams of
  equal priority (`send_fairness(false)`), so the oldest frame, which the next
  one needs to decode, goes out first. The viewer reads accepted streams
  concurrently (so a stalled stream cannot block pointer shapes or a recovery
  keyframe), reorders out-of-order frames by id with an RTT-scaled grace window
  (round trip plus the mode's margin and a small jitter cushion, clamped per
  mode: Game 10–60 ms and at most 6 frames ahead, Work 15–480 ms and at most
  32 frames ahead) so a single lost packet can be retransmitted without forcing
  a keyframe on a long-distance or relayed path, skips cancelled streams, and jumps straight to any
  arriving keyframe when an older delta is missing. Its stream limit is 512.
  Desktop QUIC connections use BBR congestion control (not CUBIC: video is
  app-limited between frames, and Quinn's CUBIC shrinks its window 30% on every
  loss without regrowing it while app-limited, which paced frames out and added
  felt latency on Wi-Fi and Tailscale; `pacer::Pacer` also reads `cwnd` as
  BBR's), a 2 ms `max_ack_delay`, a 2 s keepalive with a 20 s idle timeout so a
  short hotel-Wi-Fi or relay blackhole does not drop the session, and
  enlarged OS UDP socket buffers (up to 8 MiB) so high-bitrate frame bursts do
  not overflow default kernel receive buffers. Desktop UDP sockets are marked
  DSCP AF41 (and Linux `SO_PRIORITY` 4, the Wi-Fi video queue) so an access
  point does not queue the picture behind bulk traffic. A viewer's file
  connections stay best-effort. The host listens on one socket, so bytes it
  sends for a file are marked too. Tailscale desktop and file connections
  disable QUIC PMTUD so packets stay at 1200 bytes inside WireGuard's 1280-byte
  MTU without blackholed probes or fragmentation, while direct LAN connections
  accept with a LAN-tuned server config that keeps PMTUD enabled for full
  Ethernet/Wi-Fi frames. LAN connections also assume a 30 ms round trip until they
  measure one (`net::LAN_INITIAL_RTT`; Quinn's default is 333 ms, which
  Tailscale keeps), so a lost handshake packet is sent again after about 0.1 s
  instead of 1 s. Each video frame's 9-byte stream prefix, frame header,
  and payload are handed to Quinn in a single chunked write. A stream
  per frame lets the host cancel a frame that is no longer worth sending:
  `reset` drops whatever of it is still queued in Quinn and stops
  retransmissions. A single stream couldn't take bytes back once written.
  Changing this framing raised `proto::VERSION` to 2.
  Each frame has a 13-byte header (length, host timestamp, keyframe flag).
  When the viewer asks for `MediaFeatures::timings` in its session `Hello`
  and the host agrees in `Reply::Accepted`, the writer unconditionally appends
  eight bytes of `HostTimings`: capture-to-encoder-output time
  (`telemetry::host::HostTiming`, matched by PTS across `cap.src`, `enc.sink`,
  and `appsink`, recovering from mid-session encoder rebases and emitting `0`
  as `HostTimings::UNKNOWN_ENCODE_US` on an unmatched PTS so wire framing never
  desyncs) and the host queue wait before the frame was handed to QUIC. Older
  peers on either side send no `MediaFeatures`, so the header stays at 13 bytes.
  Encoder and decoder selection is local to each peer. The host prefers NVENC
  and tries each candidate until it produces a frame. The viewer prefers
  platform hardware decoders. A playback failure in automatic mode triggers
  a reconnect with the next decoder so it receives a fresh stream and can
  advertise the new decoder's frame-rate limit. Fallback also triggers after
  eight seconds of incoming frames without a frame reaching the video sink.
  A gap of more than two seconds in the incoming stream resets that timer. Explicit overrides select
  one element. `media::codec_description` holds the speed and trade-off copy
  for each known element; the launcher's Advanced Decoder menu and the host
  Encoder menu show it on hover (hardware is fast / low CPU and can ask for
  120 fps Game on a wired LAN; software uses the CPU and stays at the profile
  rate).
  `profile.rs` derives mode- and path-specific `EncoderPolicy`,
  `TransportPolicy`, `PacerPolicy`, and `PlaybackPolicy` structs from
  `Profile` (`Work`, `Game`, or legacy `Video`) and `PathHint` (direct LAN,
  handshake RTT, and whether either computer's hop is Wi-Fi). `Work`
  runs at 60 fps with zero playout delay
  and 4:2:0 chroma so hardware decode works across Linux, Windows, and macOS.
  `Game` does too, except on a wired LAN with hardware codecs, where capture
  is 120 fps.
  `Work` targets sharper text and higher link utilization (up to 100 Mbit/s on
  LAN, 80 Mbit/s on non-LAN, 4-frame VBV on a cable and 2 on Wi-Fi,
  quality-oriented low-latency presets,
  up to 480 ms viewer reorder grace so one retransmission can finish on an
  overseas path). `Game` targets minimum latency (120 Mbit/s and 120 fps on a
  wired LAN, 80 Mbit/s and 60 fps on Wi-Fi LAN, 60 Mbit/s and 60 fps otherwise,
  1-frame VBV on a wired LAN, on Wi-Fi, and on a high-RTT path, 2-frame VBV on
  a short Tailscale path, fastest presets including NVENC P1 with multi-pass
  and spatial AQ off, up to 60 ms viewer reorder grace). Direct LAN desktop
  connections start Quinn's congestion window at 400 KB so a frame is paced
  out as one burst. Game keeps two encoded frames queued for the network;
  Work keeps four.
  `proto::VideoFrame` owns framing on both sides. The host reserves a queue
  slot before copying an encoded frame out of GStreamer, then hands that
  payload directly to Quinn along with its header.
- Latency and bandwidth policy lives in `pacer.rs`. It has no I/O:
  `host::VideoOut` and the viewer's `receive_video` feed it events and carry
  out its decisions.
  - The appsink callback numbers every encoded frame. A frame dropped because
    the frame queue to the network is full leaves a gap in the numbers
    (`Game` keeps two slots, `Work` four).
  - The `Pacer` sends each frame unless it is waiting for a keyframe. A gap
    or a viewer report of `need_keyframe` starts that wait. While waiting it
    asks the encoder for a keyframe, repeating on the mode's retry interval
    (100 ms for `Game`, 120 ms for `Work`). A request can be lost: NVENC runs
    with an infinite GOP. The viewer keeps asking until the keyframe reaches
    it, so for one round trip plus a retransmission allowance (up to 120 ms)
    and 50 ms after a keyframe goes out, the pacer ignores its `need_keyframe`.
  - A keyframe resets every older frame still on the wire.
  - When a frame isn't acknowledged within the mode's limit plus one round trip
    and a retransmission allowance (`min(rtt, 120 ms)`: 60 ms base for `Game`,
    180 ms for `Work`, 400 ms for legacy `Video`), the pacer resets it and
    every later frame, cuts the bitrate, and waits for a keyframe.
  - Bitrate adapts using three inputs: the viewer's 50 ms `Feedback` datagram
    (minimum queueing delay since the last report, measured against a 10 to
    20 s sliding-window offset floor; stalled intervals never report 0 ms),
    sent and acknowledged frame byte rates tracked inside `Pacer`, and Quinn's
    BBR `PathStats` (`rtt`, `min_rtt`, `cwnd`, `lost_packets`).
    - On low-RTT wired LAN links, `Game` uses tight 6 / 12 ms delay thresholds
      (scaled with RTT up to 30 ms) and aims for ~85% of bottleneck goodput;
      `Work` uses 12 / 24 ms thresholds (scaled up to 60 ms) and aims for ~94%
      of bottleneck goodput. `Pacer` tracks smoothed inter-report delay jitter
      to add a small bounded cushion (up to 8 ms) on jittery Wi-Fi links and
      debounce single-interval moderate delay spikes across two reports (even
      at low Wi-Fi RTT), while severe delay (`> 2x` threshold) or sustained
      packet loss (`>= 5%` over >= 40 packets) cuts immediately.
    - When congestion hits and delivered goodput is known, cuts anchor toward
      the mode's target fraction of delivered rate so slow links drain queues
      quickly instead of stepping down slowly. Repeated hits on the same
      learned bottleneck progressively widen the cruise probe interval and
      halve the probe step so Wi-Fi and shared-LAN streams settle smoothly
      instead of oscillating into the ceiling every second, and tiny bitrate
      deltas are filtered to avoid hardware-encoder churn.
    - When the screen is mostly static and encoded bytes sit below 65% of the
      target bitrate, the pacer treats the stream as app-limited and holds the
      bitrate steady instead of inflating it blindly on empty frames or cutting
      it on moderate single-interval delay blips.
    - On clear paths, fast-start and transport headroom (`cwnd / (2 * min_rtt)`)
      climb quickly toward the mode's ceiling (80 Mbit/s `Game` or 100 Mbit/s
      `Work` on LAN, 60 or 80 Mbit/s over Tailscale) and never drop below
      1 Mbit/s. Wi-Fi on either computer, and non-LAN connections with
      handshake RTT >= 30 ms, start at 12 Mbit/s. A cable on the LAN keeps the
      higher start (50 Mbit/s `Work`, 45 Mbit/s `Game`). The wired-LAN Game
      ceiling is 120 Mbit/s; Wi-Fi Game stays at 80 and other Game paths at 60.
      The viewer sends `LinkHint` on its session `Hello` (older
      viewers send none); the host also checks its own interface, including
      the internet uplink when the socket is a Tailscale address.
    - Initial encoder setup sets the mode's VBV / CPB burst limit (2 frames for
      `Game`, 4 frames for `Work`), sized to the capture rate,
      while runtime `media::bitrate_props`
      updates only `bitrate` so hardware encoders such as NVENC reconfigure in
      place without tearing down the session. Keyframe requests and runtime
      bitrate updates run on a dedicated coalescing control thread so Tokio
      workers never block on GStreamer locks.
  - The viewer's `Receiver` passes a frame to the decoder only when it follows
    the last one decoded or is a keyframe. `framelink::Frames` scales its
    reorder grace from live RTT and `rtt - min_rtt` jitter (capped at the
    mode's `max_grace`), keeping clean wired LAN tight while letting single
    Wi-Fi retransmits land in order without triggering keyframe storms. Without
    playout delay, `Receiver` skips to the next keyframe when the decoder queue
    reaches the mode's backlog limit (8 frames for `Game`, 12 for `Work`),
    absorbing multi-frame reorder flushes without keyframe storms while the
    leaky queue before the sink keeps only the newest picture. The legacy Video
    preset holds frames on purpose, so it never skips for that.
  - The host opens each frame's stream and hands the whole frame to Quinn
    before the next, so Quinn queues frames in order. A separate task waits
    for each frame's acknowledgement and reports delivery back to `Pacer`.
  - The host sizes the QUIC send window from `Profile::send_window_for` using
    the live target bitrate and RTT (and updates it dynamically with hysteresis
    as bitrate or RTT shifts), keeping Quinn's in-flight queue bounded to a
    keyframe burst plus BDP on both LAN and adapted Wi-Fi links.
- Each Opus packet carries its capture time from GStreamer, mapped onto the
  session clock (`host::AudioStamps`), because packets reach the host's callback
  unevenly. Stamps are whole packets apart, and drift past 50 ms is corrected.
- Native interactive viewers append a microphone capability flag after
  `DisplayChoice` in the session `Hello`. Missing means false. A supporting
  host offers a bidirectional QUIC stream starting with `MIC1`. Only local
  opt-in makes the viewer accept it and write byte 1. The host replies with
  a framed `Result<(), String>` for device startup. Capture starts only on
  success. A later error string or stream closure ends sharing. Each activation
  gets a fresh stream. Reconnecting resets the viewer to off.
- Microphone datagrams start with five `0xff` bytes (invalid as a feedback
  `u32`), followed by the stream index and sequence number as little-endian
  `u32`s and one 20 ms, 48 kHz mono Opus packet. The feedback reader forwards
  them through a bounded channel without waiting. Old activations, duplicates
  and late packets are discarded. The host publishes a temporary PipeWire
  source on Linux via the dynamically loaded PipeWire 0.3 stream API
  (0.3.50+). A bounded queue supplies signed mono PCM, with silence on
  underrun. The source stops with the decoder. On macOS, the [Core Audio plug-in](../drivers/microphone/README.md#macos)
  pairs playback and capture using a 48 kHz stereo PCM ring, a 2,048-frame
  delay and silence for missing frames.
- On Windows, `src/microphone/usb.rs` exposes a temporary, capture-only USB
  Audio Class 2 device through the [usbip-win2 client](../drivers/microphone/README.md#windows).
  Computer Link supplies the descriptors and USB class requests.
  `src/usbip.rs` accepts one import on an ephemeral IPv4 loopback port with a
  random bus ID, then closes the listener. No USB traffic traverses the LAN.
  Capture transfers pull mono PCM at 48 kHz. The queue holds at most 60 ms
  and discards stale speech. The viewer waits for Windows to expose the
  input before capture starts. Dropping the sink detaches only its USB port.
- In the absence of usbip-win2, Windows can use Line 1 of Virtual Audio Cable.
  Windows and macOS accept VB-CABLE last. Both platforms fail closed if no
  supported device is found. When macOS
  auto-selects VB-CABLE for both directions, the desktop audio return is muted
  during sharing to prevent echo. Device errors leave the session running.
  `cargo test --lib virtual_microphone -- --ignored` checks a generated
  tone through the platform's virtual device and a recording client.
- Audio uses QUIC datagrams. `Game` sends 5 ms Opus (`restricted-lowdelay`)
  packets and uses 10 ms capture and playback buffers with a 2.5 ms period.
  `Work` and legacy `Video` send 10 ms packets and use 20 ms buffers with a
  5 ms period (including `wasapi2src` on Windows and child sinks inside
  `autoaudiosink`). The host waits until `Reply::Accepted` is sent before
  emitting datagrams into bounded QUIC datagram queues. On the viewer,
  `receive_audio` drains already-queued datagram bursts to keep only the
  freshest packet at startup, and then at most the profile's audio queue
  (20 ms in `Game`, 80 ms in `Work`) so startup or stall backlogs cannot pin
  the sink full. It detects missing packets from timestamp jumps, using that
  profile's packet duration (and drops out-of-order packets) and injects
  serialized `GST_EVENT_GAP` events on the audio `appsrc` streaming thread so
  `opusdec plc=true` runs packet loss concealment. The viewer's audio `appsrc`
  uses that same cap and drops the oldest sound (`Video` raises it to 200 ms
  to cover its 120 ms playout delay, and does not trim datagram bursts).
  Software decoders turn QoS off and cap
  worker threads (`media::software_threads`, at most 4, leaving one core free
  when the machine has more than two) so a slow laptop does not drop reference
  frames or spend every core on decode. NVENC writes four slices per frame so
  slice-threaded software decode can use more than one core without holding
  frames back; x264 sets sliced threads, zero lookahead, and the same thread
  cap explicitly.
- Input uses a client-to-host stream. Keys travel as physical key codes, so
  games and keyboard layouts behave like a local keyboard. Local `Ctrl+Alt`
  shortcuts release any forwarded `Ctrl`/`Alt` keys on the host when triggered
  so modifiers do not stay stuck in-game.
- The viewer's own desktop handles Alt+Tab, the Windows key and Cmd+Tab before
  any window sees them, so `client::system_keys` takes them while the session
  window is focused and the `--system-keys` policy applies (`fullscreen`, the
  default, or `always`; `Ctrl+Alt+K` and the bar's **Send Alt+Tab** switch flip
  it until the window next enters or leaves fullscreen; never in view-only
  sessions). Windows installs a `WH_KEYBOARD_LL` hook on the event loop
  thread that swallows only the key completing a system shortcut (the Windows
  keys, and Tab, Esc, Space and F4 with Alt or Esc with Ctrl) while the session
  window is in front, passing it to the session as `UserEvent::SystemKey`;
  modifiers still reach winit, and a key that was down before the hook keeps
  its key-up local. Linux X11 calls `XGrabKeyboard` with owner events on
  winit's own Xlib display, so the window manager's passive grabs cannot fire
  and the keys arrive as ordinary window events; it ungrabs in `exiting`
  before winit closes the display. macOS adds a session `CGEventTap` to the
  main run loop that takes Tab, \` and Space while Command is down and the app
  is active (it needs Accessibility permission, and is re-enabled if macOS
  disables it for a slow callback). Nothing changes on the wire: the keys are
  ordinary `Input::Key` events. Absolute mouse positions are sent as
  fractions of the host screen in Work mode (and when capture is released), and
  both host injection and viewer coordinate mapping track live negotiated caps
  across mid-session resolution changes. A captured mouse sends relative motion
  (`Input::MouseRel`). Interactive `Game` sessions enable mouse capture
  automatically and open in borderless fullscreen by default (with
  `with_borderless_game(true)` on macOS to suppress menu bar and Dock hover
  popups; `--windowed` / `--fullscreen` and the launcher's Game **Fullscreen**
  switch override the initial window state, and `Ctrl+Alt+F` toggles against the
  window's live fullscreen state). When fullscreen and uncaptured, moving the
  mouse reveals a floating top-center bar with an **Exit fullscreen** pill
  button and, unless view-only, a **Send Alt+Tab** switch
  (`client::fullscreen_bar`, rendered as an input-transparent native overlay on
  X11, Win32, and AppKit so clicks never leak to the remote host) that
  auto-hides after 2.5 s of pointer inactivity, hides immediately when the
  cursor leaves the window or loses focus, and stays hidden whenever mouse
  capture is active for gaming. Capture intent is tracked separately from the
  active OS pointer grab (`client::MouseCapture`) so Game sessions never leak
  `Input::MouseAbs` into FPS games while waiting for focus or window mapping,
  release the OS grab cleanly on focus loss and exit, and re-capture
  automatically on refocus unless the user manually released capture with
  `Ctrl+Alt+G`. When the host forwards pointer shapes (X11 and Windows hosts), a Game
  session's capture follows the host's pointer: an all-transparent shape
  (a game hiding its pointer to aim) captures the mouse if the local pointer is
  in the window, or once it enters, and a visible shape releases it and puts
  the local pointer back where it was, so the pointer can leave the window and
  the **Exit fullscreen** button shows in menus and on the desktop. Only
  changes in the host's pointer act, so `Ctrl+Alt+G` holds until the next one.
  Hosts that send no shapes keep Game capture on from the start. Before grabbing, the viewer centers the pointer inside the
  window (so Windows `ClipCursor` and macOS mouse disassociation never lock the
  pointer outside the viewer) and hides the cursor before calling
  `set_cursor_grab` (so XWayland activates pointer lock immediately). Motion
  that piles up while the stream or host injector is busy is merged into one
  move (`client::merge_motion`), never across a click, key or text, and queued
  input batches are written in a single stream write. On Linux X11, mouse, button, scroll and key injection goes
  directly over `x11rb` XTEST with batched `flush()`. Unicode text uses
  existing keysyms or spare keycodes released on disconnect. On Windows,
  hot-path mouse, button, scroll and scancode key injection uses batched Win32
  `SendInput` (with raw `MOUSEEVENTF_MOVE` for relative motion so cursor-locked
  3D games receive true relative deltas), with UTF-16 Unicode events for text.
  Windows silently drops input from an ordinary program while the pointer or
  focus is on a window with higher rights, and `SendInput` still reports it as
  sent. A Windows Security prompt under the pointer even blocks moves, which
  traps it there. `cl config` therefore offers `computer-link-input.exe`
  (`src/input_helper/`), a std-only program that `build.rs` compiles and the
  main program embeds. It is installed in Program Files with a scheduled task
  that has the highest rights and no trigger. The host starts the task with each
  desktop session and sends it the finished `SendInput` records over a named
  pipe, and the helper exits when the pipe closes. Until it connects, or if it
  fails, the host injects directly. The pipe accepts only this user and only the
  program path in the task's arguments, which need administrator rights to
  change. That does not stop malware already running as the user, which could
  replace or take over the host. The helper is separate, rather than the host
  running elevated, so that terminals, apps and builds the host starts stay
  ordinary. Raise `wire::VERSION` when the pipe format changes: setup then asks
  to install the new helper and the host ignores the old one.
  On macOS, all mouse, scroll, keyboard and text injection posts directly through
  CoreGraphics `CGEvent` in logical Quartz display points (`CGDisplayBounds`),
  avoiding Retina scaling mismatches and background-thread AppKit calls.
  The input stream has a higher QUIC priority than anything else the viewer
  sends.
- Game controllers: in interactive `Game` sessions, `Reply::Accepted` carries a
  fourth extension (`GamepadFeatures { supported, rumble }`) after
  `MediaFeatures`. When the host supports virtual controllers (Linux `/dev/uinput`
  or Windows USB/IP or ViGEmBus), the viewer polls up to four local controllers through
  Apple's `GameController.framework` on macOS (with `CoreHaptics` dual-motor
  rumble) and `gilrs` on Linux/Windows (with default deadzone/jitter filters
  off so remote games receive full stick range, and skipping Computer Link's
  own virtual controller names to avoid
  loopback feedback) and sends `Input::GamepadConnect`, `Input::GamepadState`
  (Xbox 360 button bitmask, 8-bit triggers, 16-bit sticks), and
  `Input::GamepadDisconnect` on the input stream. Consecutive analog-only state
  snapshots for the same slot coalesce in `client::merge_motion` without dropping
  button changes. Losing viewer window focus zeroes all virtual controllers via
  `Input::ReleaseAll` and stops rumble without unplugging them; session teardown
  unplugs every virtual controller. Host force-feedback updates travel back on a
  lazily opened `framelink` stream (kind byte 2, priority above video). Older
  hosts omit `GamepadFeatures`, so new viewers keep controller messages off the
  wire, and macOS hosts report `supported: false` due to Apple's restricted
  `com.apple.developer.hid.virtual.device` entitlement.
- The experimental Windows controller in `src/gamepad/usb.rs` advertises
  XUSB10 and sends 20-byte wired state reports on interrupt IN. Rumble
  commands arrive on interrupt OUT. Each controller owns a separate local
  import and detaches independently of the microphone. The client path is
  shared. `COMPUTER_LINK_GAMEPAD=vigem` selects the legacy backend.
- Pointer: an interactive viewer sets `Viewer::cursor`. An X11 host then
  watches the pointer through XFIXES (`cursor::Watcher`) and turns
  `show-pointer` off on `clxshmsrc`; a Windows host polls `GetCursorInfo`
  every 16 ms, renders a changed pointer with `DrawIconEx` over black and over
  white to recover its alpha (pixels that invert become black with a white
  outline), sends a hidden pointer as a 1x1 transparent shape, and turns
  `show-cursor` off on `d3d11screencapturesrc`. Either host then opens the pointer-shape stream (kind
  byte 1, priority above video). It sends
  `Cursor::Shape` the first time it sees an image (straight RGBA, scaled down
  by halves to fit in one message) and `Cursor::Show { id }` after that. The
  viewer makes each shape its window cursor, so the pointer moves as fast as
  a local one, and hides its cursor when the shape is fully transparent.
  While the mouse is captured the viewer's cursor is hidden, so it sends
  `Input::DrawPointer { on: true }` and the host draws the pointer into the
  video again until the mouse is released. Xorg refuses `GetCursorImage` on a
  connection that was open when a cursor's owner went away (`xsetroot` does
  that), so the watcher reads such a shape over a new connection. macOS
  hosts, view-only viewers and older builds keep the pointer in the video. Programs that move the host's pointer themselves aren't followed:
  the viewer's cursor stays under the viewer's mouse.
- Timing: every packet carries the host's session clock. The client maps it onto
  its own clock using a 10–20 s sliding-window minimum offset (`telemetry::SlidingMin`,
  shared with `pacer::Receiver`), so audio and video share a timeline without long-term clock drift inflating
  reported jitter (and video arrival jitter uses a video-only window so small
  audio datagrams do not bias it).   Work plays frames as soon as decoding finishes. Game does too, except on
  macOS, where the viewer holds one frame (8 ms at 120 fps, 16 ms at 60) and presents on
  the clock: a frame that arrives early waits out that frame, and a frame
  more than one frame late is dropped, so the delay stays put instead of
  jumping. Both use a one-picture leaky queue between decoder and sink, so a
  clump of frames cannot queue for the rest of the session. The legacy
  desktop Video wire value still adds 120 ms of playout delay and shows every
  frame. A Game session on macOS also marks the process latency-critical, so
  timer coalescing does not bunch wakes, and stops combining mouse motion
  into one event per display refresh while the pointer is captured.
- The viewer's Picture setting lifts contrast and saturation on an OpenGL
  video sink (`glimagesink`'s GPU color balance). Subtle is contrast 1.025
  and saturation 1.04; Strong is 1.08 and 1.12. Either channel can be turned
  off, which uses 1. It adds no pipeline elements or queues. The launcher
  stores the choice and sends it to an open session, which applies it on the
  next frame. `cl connect` defaults to Subtle with both on (`--no-contrast`,
  `--no-color`, `--picture strong`). Windows `d3d11videosink` has no color
  controls, so that viewer leaves the decoded picture unchanged and logs it.

After a QUIC idle timeout, the viewer drops the old media pipelines, releases
mouse capture, and retries the original connection options for up to 20
seconds. A successful handshake starts fresh pipelines, clipboard exchange,
and input and file channels in the existing window. Events from the old
connection are ignored during recovery. A normal disconnect ends the viewer.

### Desktop streaming performance log

The viewer takes a snapshot of its received video frame and byte counts and
frame arrival jitter about every five seconds via `telemetry::viewer::ViewerTelemetry`.
The same snapshot supplies the terminal summary and a JSON line with video rates,
QUIC round-trip time and path deltas (`min_rtt_ms`, `cwnd_kb`, `quic_lost_packets`,
`quic_congestion_events`), average, p95, and maximum jitter, the viewer build,
drop and skip counts (cancelled frames, reorder timeouts, keyframe jumps,
receiver/backlog skips, decode drops), audio PLC and burst-trim counts, and the
per-stage times (`performance::Stages` plus additive `p95`/reorder fields):
the host's encode and queue times from `HostTimings`, the time each frame's
bytes took to arrive after its header, reorder grace wait inside `framelink::Frames`,
and decode time from pushing a frame
into the playback pipeline until its picture reaches the video sink. Zero-frame
stall windows still log to the terminal without writing fake `0.0 ms` records
to `performance.jsonl`. The
host queue time is taken when the frame is handed to QUIC, while the host also
records QUIC stream-open and send-window wait, conversion versus encode time,
`Pacer` target/delivered rates, loss, and adaptation counters, and pre-encode,
queue-full, and cancellation drop counts in a 5-second
`host timing:` info log (`telemetry::host::HostTiming`). Transfer starts once
the header has arrived, so it leaves out one-way network delay (the round-trip
time covers that). Forwarded samples keep the `Sample` encoding older builds
expect and carry `Stages` as the fourth `Hello` extension and optional
`TelemetryDetails` (tail percentiles, drop counts, audio/QUIC counters, and
non-identifying `SessionContext`: `profile`, `route`, `encoder`, `decoder`,
`resolution`, `viewer_os`) as the fifth (`proto::HelloExtensions`). The
record has no wall-clock timestamp, session identifier, or peer or user
data. It stays in the local application data directory.

The viewer also sends each sample to its window event loop. Pressing
`Ctrl+Alt+S` toggles a compact, input-transparent top-right stats HUD
(`client::stats_hud::StatsHud`, backed by `fullscreen_bar::OverlaySurface` on
Linux X11, Windows Win32, and macOS AppKit) that works even in fullscreen
`Game` sessions. On Linux, `StatsBorder` also stacks received FPS, video
bitrate, round-trip time and measured stage times in the right black border
when the HUD is on and pillarbox space exists; the border window is created
the first time the HUD opens.

The 5-second viewer tick still logs a summary and emits launcher
`SessionStats`. Local `performance.jsonl` writes and Tailscale forwarding
start only when `cl performance forward` has configured a destination.
`cl performance` still prints the log path. Viewer processes share a file
lock when writing and retry briefly on lock contention instead of dropping
samples. At the 256 KiB limit the writer replaces the file atomically with
the newest half starting at a complete line and the new sample. A
non-blocking `performance::PerformanceReporter` handles both local writes
and Tailscale forwarding off the 5-second tick loop, reusing one QUIC
endpoint and connection to the performance master.

A viewer configured with `cl performance forward` sends each new sample to
the specified Tailscale address. The host accepts `Request::Performance`
only from Tailscale peers owned by the same user and when configured as a
performance master. It validates and stores the same fields as the local
viewer and adds no peer metadata. The viewer uses a short timeout and keeps
its local sample if forwarding fails.

### Screen preview

The launcher's Screen card asks the selected host for `Request::Preview {
max_width }` over Tailscale, or `LanPreview { ticket, max_width }` with a LAN
ticket or saved key, through `peer::open_route` with `Traffic::Desktop`. The host checks the same identity as for a session
but doesn't take the session slot, and serves up to four previews at once.
While a desktop session is active, previews stop their capture pipeline and
send length-0 unchanged keepalives every two seconds until the session ends, so
they do not compete with gameplay for capture, CPU or bandwidth. It
runs `media::host_preview`: the screen at 1 fps, scaled down with Lanczos to
`max_width` (the launcher asks for 2560) and delivered as RGB with its row stride.
The Rust `image` encoder writes a quality-92 JPEG with 4:4:4 sampling from the packed rows. It waits for the first picture
before answering `Reply::Preview`, so a capture failure arrives as a refusal.
Then each picture follows on the control stream as a `u32` length and the
JPEG. An unchanged screen encodes to the same bytes, so the host sends a
length of 0 instead. The viewer (`preview::Viewer`) decodes each picture off
the UI thread and scales it with Lanczos to the card's size in physical
pixels, which the launcher draws at 1:1. It reconnects with backoff after
failures. The empty card wraps that error and keeps "Trying again…" visible
under it. It closes the connection when the card hasn't been drawn for 5
seconds (for example when the launcher is minimized). Replacing the preview
closes its QUIC connection. The host logs a connection number with each
preview so overlapping starts and stops can be matched. An older host drops
a preview request it can't read, which the viewer reports as a host that
needs updating.

### Host load

While the selected host is hosting, the launcher's header asks it for
`Request::Load` over Tailscale, or `LanLoad { ticket }` with a LAN ticket or
saved key, through `peer::open_route` with `Traffic::Desktop`. The
host checks the same identity as for a preview, doesn't take the session
slot, and serves up to eight watchers at once. It answers `Reply::Load`, then
sends each `HostLoad` (CPU and GPU percent and °C, each optional) on the
control stream. One measuring task (`load::Feed`) serves every watcher: the
first watcher starts it, it measures half a second later and every two
seconds after that, and it stops ten seconds after the last watcher leaves, so
NVML is sampled at most once per reading however many launchers watch. A
watcher that joins a running feed gets the latest reading at once, unless it is
over five seconds old, as after a sleep. Those ten seconds let the phone panel,
which opens a connection for each poll, reuse the feed. CPU usage is the busy share of `/proc/stat`
(idle and I/O wait count as idle) or `GetSystemTimes` between readings. The
CPU temperature is the Linux `coretemp` package or `k10temp` `Tdie`/`Tctl`
sensor, falling back to a CPU thermal zone. Windows (`hardware/windows_sensors.rs`)
uses performance counters for the hottest ACPI thermal zone, the CPU clock, the
CPU package's `Energy Meter` and GPU engine use, plus `D3DKMTQueryAdapterInfo`
for GPU names and temperatures and a storage property query for drives. macOS
(`hardware/macos_sensors.rs`) uses the HID event system and SMC for temperatures
and fans, IOReport for the clock, and direct IOKit `IOAccelerator` / `AppleSmartBattery`
property queries for the GPU and battery (with `sysctl` `NET_RT_IFLIST2` for 64-bit
network counters in `hardware.rs`). On Linux, GPU
readings combine NVML and `amdgpu`'s `gpu_busy_percent` and hwmon sensor.
Windows and Linux share the fan module's NVML handle. Windows motherboard fans
come from PowerShell, which can take seconds to start, so `fans::latest` runs it
in the background and the feed sends the last speeds it found, or none at first.
A probe that takes over 30 seconds is stopped and tried again after five minutes. Missing individual
sensors leave their fields empty. The feed primes its sampler before the
first published reading so CPU %, network and RAPL power already have a
baseline after the half-second wait. Transient counter read failures keep the
previous baseline instead of clearing it. The viewer (`load::Watcher`) reconnects with
backoff up to 30 seconds, which keeps an older host that drops the unknown
request cheap, hides readings older than 7 seconds, and disconnects when the
header hasn't been drawn for 5 seconds.

The retired `Request::Library` and `Reply::Library` variants keep their
postcard indexes so file-transfer and other protocol messages stay compatible.
Hosts refuse the old library request.

### Power controls

The launcher and `cl power` send a standalone `Request::Power` over QUIC. The
host handles it after the same-owner Tailscale identity check, independently
of the desktop session slot. Sleep, shutdown and restart use the host OS's
power management under the host account. `Reply::PowerAccepted` acknowledges an
accepted OS request or a sent wake packet. A power transition can interrupt the
connection before a reply arrives. For restart, the launcher reports the
request result because a reboot may complete between device list refreshes.

Wake-on-LAN broadcasts a magic packet to UDP port 9 on the sender's private
and link-local IPv4 subnets. The client can send it directly or ask an
authenticated, awake Computer Link host on the target's LAN to broadcast it. The
launcher keeps the target's MAC address and optional relay in its preferences.
Power protocol variants are appended so existing wire tags stay compatible.
`Power::Restart` follows `Power::Wake` in the action enum.

### Phone power panel

The separate `cl power-agent` process serves the power panel on its
Tailscale IPv4 address and configured TCP port. On Linux and Windows,
`cl config` registers it at sign-in independently of desktop hosting. On
Linux that is its own autostart entry. On Windows it shares Computer Link's single
Run-key entry, so Task Manager lists `computer-link` once: `background-host --login`
starts the agent, then hosts only if Host at sign-in is on. The browser uses HTTP inside Tailscale’s encrypted
WireGuard tunnel. The host checks the connecting address with Tailscale
before it handles any HTTP requests and accepts only untagged devices from
the same account. That whois check is the only browser access control; there is
no enrollment code or session token. The agent rebinds when the local Tailscale
identity or configured port changes.

The launcher **Phone panel** dialog shows a QR code and copyable URL for
`http://{tailscale-ipv4}:{port}/power/` with no fragment. Any phone already on
the same Tailscale account can open it. The listener is bound to the Tailscale
IPv4 address, and `accepts_peer` refuses any peer outside the tailnet (loopback,
LAN and public addresses). The server checks the exact origin and JSON content
type for POSTs. The browser keeps the selected computer, its Computer Link port
and its Wake-on-LAN MAC address in local storage.

Each computer is a page of a sideways-scrolling deck, and the chosen one is in
the address (`/power/#<address>`). On an iPad the neighbours show at the edges.
A page draws the computer's screens to scale (`screens.js`, shared with the
desktop page), and tapping one opens the desktop on it. Below are the hardware
readings, tool sheets (`tools.js`), hosting/session controls, and power actions,
plus a sheet for the MAC address and port. Only the selected card’s controls
participate in keyboard navigation. The computer and file tabs use the arrow
keys to move focus and Enter or Space to select, so exploring tabs does not
start network requests. Job statistics wrap below the job name when needed.
Offline cards omit the preview and unavailable tools.

The Files sheet captures the address, port and destination folder at the
start of each upload batch. Changing the target clears the staged files,
folder and sync options. An ongoing upload keeps its original destination
and names that computer in the progress message. Browsing cancels superseded
directory reads and enables **Send here** only after a successful listing.

The panel and desktop use vertically scrolling sheets. Long host names and
paths wrap, and fan sliders move to their own line when space is tight.
Keep layout rules in the external stylesheets. The panel's content security
policy blocks inline style attributes, including those set by `tools.js`.
The shared styles suppress overscroll and iOS long-press selection on controls.
Text fields and terminal output still allow selection for copying and editing.

`GET /power/picture?address=&port=&screen=` returns one JPEG of a screen: the
relay opens a `Preview` of that host, takes the first picture and closes it. The
page refreshes previews every 2 seconds when live preview is on (20 seconds when
off), and not while its desktop is in use, when hosts pause previews.
The colours in `base.css` are the launcher's (`src/gui/theme.rs`). The panel
lists same-owner computers from Tailscale (`GET /power/devices`, with `os`,
`last_seen`, `relayed`, `relay_region`, and `dns`; `?refresh=1` bypasses cache),
and supports manual Tailscale name/IP resolution (`GET /power/resolve`). For the
selected computer, `GET /power/status?address=&port=` probes that host over QUIC
(5 s budget) and takes one `Load` reading (`HostLoad` + `HostHardware`, plus
`HostActivity` and full `HardwareDetail` when `detail=1` is passed) along with
`HostDisplays` and `topology_capable`.

Additional same-origin Tailscale endpoints on the power service reuse existing
host QUIC requests without adding new postcard variants:
- **Files, sync & backups** (`src/phone/files.rs`): `GET /power/files/list`,
  `POST /power/files/upload`, `GET /power/files/download`,
  `GET /power/files/received`, `GET /power/files/received/get`,
  `POST /power/sync`, `GET /power/backups`, `POST /power/backups/run`.
- **Terminal** (`src/phone/terminal.rs`): `POST /power/terminal/open`,
  `GET /power/terminal/poll`, `POST /power/terminal/input`,
  `POST /power/terminal/resize`, `POST /power/terminal/close` (prefers
  Computer Link's built-in host PTY via `Request::Terminal` / `Request::LanTerminal`,
  falling back to a local SSH PTY via `egui_xterm::pty::PtyBackend` when the
  target is not hosting).
- **Display topology** (`src/phone/displays.rs`): `GET /power/displays` and
  `POST /power/displays` (`Request::Displays`).
- **Coding agents** (`src/phone/agents.rs`): `GET /power/agents`
  (`Request::AgentActivity` + local `mcp-commands.jsonl` and MCP setup status).
- **Host/session/process/clipboard controls**: `POST /power/hosting`,
  `POST /power/session/end`, `POST /power/process/stop`, `POST /power/clipboard`,
  `GET /power/sessions`, `POST /power/sessions/close`.
Sleep, shutdown and restart run locally for the relay or use the target's power
agent over HTTP. The native endpoint requires a non-safelisted identifying
header, accepts no browser Origin, and uses the same-owner Tailscale check
before dispatch. Clients can fall back to the existing QUIC power request for
older hosts when the agent is absent or explicitly rejects the route. Wake
sends the magic packet from the relay's LAN, so the relay must stay online
separately from the sleeping computer. The panel never opens a desktop session
or claims its slot. The retired `Request::RetiredPhoneLink` and matching reply
keep their existing wire tags.

### Phone desktop

`/power/desktop` shows a computer's desktop in a phone's or tablet's browser.
The page is plain `http://`, where browsers refuse WebCodecs, WebTransport and
the async clipboard. They allow WebRTC that only receives, so video and sound
use that.

- **Bridge.** The page posts an SDP offer to `/power/desktop/offer` along with
  optional `profile` (`work`/`game`), `fps` (`auto`/`60`/`120`), and `view_only`.
  The power service answers it (`str0m`), and once the browser's data channel
  opens it joins the host over Tailscale as an ordinary viewer with the chosen
  profile and frame rate. Frames and Opus packets are passed on without
  decoding, and host clipboard updates (`HostControl::ClipboardAvailable` +
  `EnableClipboard`) and gamepad inputs (`Input::Gamepad*`) are bridged over the
  data channel. Active browser sessions are tracked in memory for
  `/power/sessions`. The page asks its browser to hold sound for 60 ms, and
  video not at all. The host needs no code for this, and a try that fails never
  takes over a session.
- **View only.** The session bar replaces Keyboard with a View only button
  that opens session options. The page hides clipboard and shortcut controls
  and suppresses remote input while keeping local zoom and session controls.
- **Addresses.** Browsers hide their addresses behind `.local` names there.
  The bridge uses each candidate's port with the Tailscale address the request
  came from. It listens on a fresh UDP port on its own Tailscale address and
  sends first, which opens this computer's firewall for the replies, so no
  firewall rule is added.
- **Bitrate.** `str0m` estimates what the phone's link carries. The bridge
  works out how much sent video that leaves waiting and reports it to the
  host's pacer as queueing delay, so the pacer adapts as for any viewer. Past
  500 ms it skips to a keyframe.
- **Recovery.** The page checks ICE, the data channel and presented video
  frames. After 10 seconds without a frame it tries playback again and asks
  the bridge for a keyframe, using the same rate-limited path as WebRTC's own
  keyframe requests. If the picture stays frozen for another 5 seconds, or
  the transport fails, the page opens a new peer connection. It allows up to
  five automatic retries with increasing delays and gives a brief ICE
  interruption time to recover. Retries wait until the page is visible and
  the browser reports that it is online. The bridge marks host restarts and
  transport timeouts as retryable. A reported takeover ends automatic recovery.
- **Backgrounding.** The page releases held inputs when hidden. When it
  returns, it resumes playback and waits for a fresh picture before accepting
  new input. Navigating away cancels signalling and closes its peer connection.
- **Input.** JSON on the data channel becomes `Input` messages. The page moves
  its own pointer, drawn from the host's shapes, and sends absolute positions.
- **Touch.** The whole picture is a trackpad on every device, so no space goes
  to a separate pad: drag moves the pointer and taps click where it is. An
  Apple Pencil presses where it lands instead.
- **Keyboard.** The device's own, over a hidden field whose edits are sent as
  text. A row above it has the keys it lacks. Key codes are `winit`'s names, so
  the Windows key is `SuperLeft`.
- The service doesn't restart onto a new version while a desktop is open.

## Host lifecycle and launcher

The launcher's device sidebar shows a **Clear filter** button while a query is
present. Activating it restores the full list and focuses the filter field.
Outgoing desktop sessions are listed in that same column, in the gap under the
device list and above **This computer** (`sidebar_body`). The device list and
the session list scroll separately, so a long device list doesn't push the
sessions off screen. A window under 820 points folds the column away and shows
**Sessions** below the screen instead.

The shortcut beside an empty filter is as wide as its key cap, so **Ctrl K**
stays inside the field. **Refresh** says it is already looking for devices
while a refresh is running.

On Linux X11, a per-user XDG startup entry runs the supervisor at sign-in.
It restarts the host after an unexpected exit. The supervisor and host coordinate
with foreground starts through a private Unix socket and a per-user lock.
The listener waits for Tailscale and replaces its endpoint when the local
Tailscale address or identity changes. Probe requests use listener state.
`Reply::Info` to `Probe` and `LanProbe` carries the `proto::HostBuild`
extension, the host's git commit (`update::commit`). The launcher stores it
per device and shows it on each sidebar row and on the selected device card
(`view::build_mark` / `view::build_label`). A commit that `update::differs`
from its own and that it hasn't compared before starts an update check at once when
automatic updates are enabled
(`updates::Watch::compared`), still only while idle, so whichever computer is
behind sees **Update to** and builds without waiting for `CHECK_EVERY`.
Only an authorized desktop request holding the session slot starts capture and
input. Session workers clean up before releasing that slot.

One viewer uses a desktop at a time, and the newest one wins. A desktop
request that finds the slot taken (`Shared::take_over`) closes the holder's
connection with the `proto::TAKEN_OVER` close code and a reason naming the new
device, then waits up to `TAKEOVER_WAIT` (4 s) for that session to release the
slot. The wait comes out of `START_BUDGET`, which starts when the request
arrives, so the viewer's 15 s reply timeout still holds. If the old session
doesn't end in time, the request is refused. A viewer closed with
`TAKEN_OVER` ends with that reason (`session ended: <device> took over this
desktop`) and doesn't reconnect, so two viewers can't keep taking the desktop
back from each other. Viewers that retry after a failed decoder or a timeout
take over their own stale session the same way.

`Request::EndSession` (Tailscale only, sent by the launcher's **Disconnect**
button through `hosting::end_remote_session`) ends the session without
starting one: `Shared::end_session` closes the holder the same way, with the
reason `<device> disconnected this session`, and answers
`Reply::SessionEnded(bool)`, saying whether a session was running.

On Windows (`hosting/windows.rs`) the same supervisor and `host --managed` pair
starts from a `CurrentVersion\Run` value (`background-host --login`). The
supervisor frees the console it is started with and shows a tray icon
(`tray.rs`, `tray-icon` on its own Win32 message-loop thread) with the host's
state, Open Computer Link and Stop hosting. Control uses per-user named pipes
(`\\.\pipe\computer-link-<user>-host` and `-supervisor`) speaking the same
`S`/`Q` bytes, with a length-prefixed JSON reply so the server can wait for the
client to read before closing. Lock files under `data\run` mark running
processes. The stop marker records the logon session ID (token
`AuthenticationId`), so a stop lasts until the next sign-in. The managed host
runs in a kill-on-close job object, so ending the supervisor ends hosting.

The launcher manages the host through the local socket. It launches each outgoing
desktop connection in its own process so connections to different PCs can run
concurrently. Each viewer keeps its own window, stream, and session controls.
Viewer processes take a file lock while merging LAN pairings into
`lan-hosts.json` so concurrent connections preserve each other's entries.
If the lock stays busy for 500 ms, the viewer logs a warning and continues
the connection with its current ticket.
The launcher sends commands to the selected viewer one per line on stdin
(`show`, `mute`, `unmute`, `toggle-mute`; `client::read_commands`, skipped when
stdin is a terminal). On the connection card, the primary button is **Connect**,
**Show** when this launcher already has a live desktop with a known route on
the selected host, or **Take over** when another computer holds the session
slot. **Show** asks the window manager to restore and focus the viewer (from
that primary button, and from the session row). An X11 launcher includes its
window ID in the request, and the Windows launcher grants the viewer permission
to take the foreground. A compositor can still decline the focus request. The
client mutes through a `volume` element in its audio pipeline and emits a typed
`ChildEvent::SessionMuted` event on `stderr` (alongside its human log line),
so Ctrl+Alt+M in the window and the launcher's Mute buttons stay in step. A
reconnect keeps the last `audio` flag so Mute does not disappear while the
stream rebuilds. While a desktop session is live, the connection card's FPS row
also shows the effective fps from `ChildEvent` stream stats.

### Child process events (`src/events.rs`)

When the launcher or MCP server spawns `cl` subprocesses (`connect`, `send`,
`get`, `sync`, or foreground `host`), it sets `COMPUTER_LINK_EVENTS=1` in the
child's environment. Emitters (`client`, `peer`, `transfer`, `sync`) write
single-line `@cl-event <json>` records of `events::ChildEvent` directly to
`stderr`, bypassing `env_logger` formatting and `RUST_LOG` filtering. The
launcher's reader thread (`gui::Proc::spawn`) parses `@cl-event` lines through
`gui::apply_event` and keeps them out of the Activity log; human log lines
remain cosmetic (apart from `ERROR` lines and non-timing foreground host
status). MCP's detached `start_session` watches for
`ChildEvent::SessionConnected` and skips `@cl-event` lines when extracting
failure reasons.

The CLI entry point writes fatal command errors directly to stderr as
`[cl ERROR] <message>`, even when `RUST_LOG` suppresses logging. The launcher and
MCP recognize the `ERROR` level in this format.

On a wide window the launcher's right column is the hardware dashboard for
the selected computer (`hardware_dashboard`, a resizable `egui::Panel` that
opens at 332 points, never narrower than 300, and always leaves 360 for the
screen). While that computer is hosting, including when it is Busy in a desktop
session, the same `Load` / `LanLoad` feed that used to fill the header CPU/GPU
meters carries `HostLoad` plus a
`HostHardware` extension from `hardware`: CPU usage, clock, load and
temperature; each GPU; memory and swap; mounted disks with temperatures the
kernel publishes; throughput of the physical Ethernet and Wi-Fi adapters; and
power. Power is a whole-PC best guess: battery discharge while unplugged, or
else the platform RAPL domain (plus discrete GPU) or CPU package, DRAM and GPU
sensors, inflated by a fixed unmetered allowance and typical PSU efficiency and
labelled `Whole PC · estimate`. The dashboard also shows a rough $/hour at
`$0.15/kWh`. Under that, Activity lists up to eight processes using at least
1% of the CPU or a noticeable amount of memory (`HostActivity`, the extension
after `HostHardware`). Each row shows resident memory and a labelled CPU share
(`12% CPU`, or `– CPU` before the second sample). Stop sends
`Request::StopProcess` (or `LanStopProcess` on a direct LAN connection) and the
host signals the process only when its name still matches; it refuses pid 1 and
its own process. During a desktop session the host repeats the GPU rows and
the Activity list for up to ten seconds and still measures CPU, memory, disks,
network, temperatures, and power on each sample. The readings above Activity stay put, and only the process
list scrolls (with the scroll bar hidden; the wheel still moves it). The
readings column always leaves a strip for Activity, so a near-full set of
readings cannot crush that list into a clipped half-row; a column too short for
every reading cuts off the lower readings so Activity stays on screen. A reading
the host doesn't expose is omitted or shown as a dash.
Hover a shortened disk path to read the full mount. Older hosts that only
send `HostLoad` still show CPU and GPU.
The column is left out when the sidebar has folded away (under 820 points) or
the central area is narrower than 660 points, so a small window keeps the room
for the screen. The header no longer shows the compact CPU/GPU meters or the
Ethernet/Wi-Fi Computer Link rate chips.

**Terminal**, beside **Files**, opens an interactive shell across the workspace
and leaves the hardware column in place. The shell takes keyboard focus when
opened, including when returning to an existing session. It is available for the
local computer, manual addresses, and any online, hosting, or LAN-paired peer. **Close**
returns to the computers. The choice is saved as `terminal_shown` and starts
closed; the older `terminal_open` sidebar flag is not read. When the terminal
is open:

- For **this computer**, it spawns the OS's default shell directly in a local
  `egui_xterm` PTY.
- For a **remote computer**, it connects over Computer Link's authenticated QUIC
  connection (`Request::Terminal` over Tailscale or `Request::LanTerminal` with
  a saved LAN key, answered with `Reply::Terminal` and framed
  `TerminalClientMsg` / `TerminalHostMsg` messages in `src/remote_terminal.rs`),
  which runs the host OS's default shell in a cross-platform PTY without
  requiring an SSH server, password, or host key prompt.
- If the peer is not hosting Computer Link or runs an older host without
  `Request::Terminal`, it automatically falls back to the local OpenSSH client
  (`StrictHostKeyChecking=ask`), using the optional SSH user name saved as
  `terminal_users`.

An active terminal session stays on its original device when the workspace
selection changes and continues to receive output while the terminal is closed.
Automatic launcher restarts wait for active terminal sessions to exit. The
terminal keeps the final output after the shell exits. Its header can clear that
output, disconnect an active session or reconnect to the same device (Enter in a
finished terminal does too).

The shell's size follows the visible grid: `egui_xterm` forwards resizes
(debounced 150 ms) over `TerminalClientMsg::Resize` (or the local/SSH PTY).
While the terminal is closed, `poll_hidden` lays it out in room derived from the
last visible grid (half a cell of slack per axis), so it keeps the same columns
and rows and the remote never reflows. In a narrow window the open terminal
fills the workspace. Ctrl+= / Ctrl+- / Ctrl+0 change the terminal font zoom,
saved as `terminal_zoom`; they are consumed before the terminal sees them and
before egui's own window zoom. SSH fallback runs with `ServerAliveInterval=15`
and `ServerAliveCountMax=3`, and PTY/transport errors are logged and shown in
the status line.

`net` builds every QUIC endpoint on a socket wrapped by `traffic::counted`,
which adds each datagram's size to process-wide counters per remote address. A
process that has opened one writes `<ip> <received> <sent>` lines to a file
named after its PID once a second while the counters change, and every 30 s
regardless (in `$XDG_RUNTIME_DIR/computer-link-traffic` when set, otherwise a
per-user temp folder on macOS and Windows, or `traffic` in the data folder
elsewhere). `traffic::Meter` can read those totals;
`traffic::link_for` and `traffic::links` still classify which physical
Ethernet or Wi-Fi interface a remote address used. The selected computer's
own adapter throughput for the hardware dashboard is measured on the host
instead (`hardware`, via `HostHardware`).

When `cl` or `cl gui` starts from a terminal (stdin or stderr is a TTY), it
does not run the window itself. If a launcher is already open, `cl gui` asks
that one to come forward by rewriting `launcher-focus`. A plain `cl`
(`launcher::reopen_detached`) writes `launcher-focus` starting with `restart`
instead. The open launcher agrees, by locking `launcher-closing.lock` and
closing, only when no outgoing session, backup or update build is running
(`Gui::idle_for_restart`); otherwise it comes forward. `cl` waits 5 s for
that answer, then for the old launcher to exit, and starts a new one. With no
answer, `cl` asks in the terminal whether to close it anyway, which ends what
is running, and then closes it the way `cl restart` does. A launcher that
predates the restart request treats it as a focus request, so it gets the
same question. With no launcher open, either command starts `cl gui --ready-file` in a new session
(`setsid` on Linux, `DETACHED_PROCESS` on Windows) with its output appended to
`launcher.log` (rotated to `launcher.log.1` above 1 MiB, like `host.log`), waits
up to 15 s for the ready file, and exits. A failed start appends a
`launch failed:` line before the terminal error, so the next attempt does not
erase the previous one. `cl restart` uses the same path. `cl gui --foreground`
keeps the old attached behaviour.

When the first launcher of a login opens, a background thread makes the `cl`
terminal command available, so opening Computer Link by double-click is enough to use the
CLI. It changes only per-user files and does nothing once the command exists.
On Linux it installs the per-user copy if there is none and links
`~/.local/bin/cl` to it. An existing copy is left for `cl config` to update,
because that flow can offer to restart a running background host. On Windows
it writes a `cl.cmd` shim next to `computer-link.exe` (a `.cmd`, so it never shadows the
MSVC `cl.exe` that build tools look up) and adds that folder to the user Path.
On macOS and other Unix systems it links `~/.local/bin/cl` to the running
program, relinks a dangling
link after Computer Link moves, and adds `~/.local/bin` to the shell's login profile
unless the profile already mentions it. The program file is `computer-link`;
only the command is `cl` (`COMMAND` in `src/lib.rs`, also clap's `bin_name`).

## Maintenance and recovery

The launcher runs maintenance commands as subprocesses off the UI thread. The
benchmark uses synthetic video, the Work encoder policy and an unsynchronised
decoder sink. Frame timestamps are measured locally. Diagnostics read the
existing performance log and optionally time a Tailscale host probe. No
benchmark or diagnostic changes the stream policy.

Desktop sessions hold a shared file lock while active. Automatic
builds and scheduled backup starts wait while this lock is held. An already
running job continues, and manual backup requests still work. A busy host
defers remote updates. A legacy peer may still initiate a build before it
receives the upgrade.

The local history keeps up to 1,000 completed operations. It is independent of
the anonymous performance log. Unit tests and processes launched with
`COMPUTER_LINK_NO_HISTORY` set skip history writes. Snapshot manifests index relative paths and
SHA-256 digests. Restoration enumerates the actual tree into a fresh directory
and compares it with the manifest. A manifest is never a list of write targets.

## Updates

The appended `UpdateHealth` request and reply carry running, installed,
automatic update and last failure information over the authenticated Tailscale
control path, with a trailing `HealthPostponed` extension carrying any
postponed background update commit and reason (omitted by older hosts and
ignored by older clients). Older hosts fall back to a regular probe. The updater keeps a
`.previous` copy next to each executable under the update lock. After replacement
it runs a bounded startup check for the expected full commit, settings, media
initialisation and QUIC endpoint creation. A failed check restores every changed
target before releasing the lock. This check does not cover later crashes or a
complete desktop login. The installing version must already support rollback.

`build.rs` records the commit (`COMPUTER_LINK_COMMIT`) and the main checkout
(`COMPUTER_LINK_REPO`, from `git rev-parse --git-common-dir`, so a build in a linked
worktree still points at the user's clone) and adds the short commit to
`cl --version`. The commit date, when available, precedes the final
`(commit)` field. Installed updaters compare that field with the expected
short or full hash before replacing the executable.
It reads `CARGO_MANIFEST_DIR` at runtime (not `env!`), so a
build-script binary cargo reused from another package path still records the
checkout being built. It reruns when `HEAD`, the branch ref, or the updater's
`.computer-link-commit` stamp changes, so local edits don't trigger a rebuild.
Debug builds (`cargo test`, `cargo clippy`, `cargo build` without `--release`)
skip all of this and call themselves `(debug build)`: rerunning the script
recompiles the whole crate, which would make every commit cost a full rebuild.
They can't update themselves, and other computers show no commit for them.
A build without `COMPUTER_LINK_COMMIT` can never update itself, so when `git`
can't run it reads `HEAD`, the loose ref or `packed-refs` from `.git` itself
(following a worktree's `gitdir:` and `commondir`). If that fails too it prints
a cargo warning and watches a path that never exists, so cargo reruns it on
the next build. An earlier version cached a failed lookup until `build.rs`
itself changed. Without a commit or checkout, a plain `cl` prints why updates
are off, and the launcher shows it once in its notice bar
(`update::unavailable`).

A plain `cl` in a terminal runs `update::on_launch` before `launcher::open`.
`cl update` runs the updater by itself. `cl update --force` rebuilds and
reinstalls the upstream commit even when this build already matches it
(wiping this package's release artifacts first so cargo cannot no-op); it
still refuses builds that are ahead of upstream. The plain `cl` steps:

1. Skip everything without a terminal on stdin and stdout, or with
   `--skip-checks` or `COMPUTER_LINK_SKIP_CHECKS`. An open launcher doesn't skip
   the steps, since `cl` restarts it afterwards.
   Take `update.lock` in the data directory so two runs don't build at once,
   and record the holder (source, PID, stage, start time) in `update-lock.json`
   (a separate file so Windows byte-range locks don't block readers).
   When another process (such as the background host, a remote update, or the
   open launcher) already holds `update.lock`, a plain `cl` reports who holds
   it and opens the launcher right away instead of blocking the terminal; the
   launcher restarts onto the new version once that update finishes. `cl update`
   waits up to ten minutes (printing holder and stage updates about every 30 s)
   and skips rebuilding if the other update already installed the upstream
   commit, or errors after ten minutes so scripts don't treat a stuck lock as
   success.
2. Fetch the configured upstream branch into its remote-tracking ref in
   `COMPUTER_LINK_REPO`. An explicit refspec also works for a clone that only
   tracks `master` when it migrates to `main`. It preserves the user's
   `FETCH_HEAD` and runs with `GIT_TERMINAL_PROMPT=0`,
   the `http`, `git` and `ext` transports disallowed (the result is built and run
   without asking, so the server must be authenticated), and one 20 s limit
   shared by the branch migration and fallback. Build only when the running
   commit is an ancestor of `origin/main`. A build with unpushed or unknown
   commits is left alone.
   `update.json` remembers a commit that failed to build, and a plain `cl`
   doesn't retry it.
3. Build the commit with `cargo build --profile release-update --locked` in a detached worktree,
   `target/update/src`. Set `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` to
   `target/update/build` and read the binary's path from
   cargo's JSON messages. After checkout it updates `.computer-link-commit`
   when its contents change so `build.rs` reruns for the new commit. It then
   checks that `computer-link --version` finishes within five seconds and
   names it; a mismatch (cargo reusing a build-script unit from the main
   checkout in the shared target dir) deletes that package's build artifacts
   and builds once more. A build that fails at the link step (`linking with`),
   the symptom of a stale incremental cache, gets the same wipe, which also
   removes the package's build, fingerprint and incremental artifacts across
   Cargo's cache layouts,
   and one more build. Both recovery cases share one retry. The user's
   checkout gets only the fetch. Its branch, index and uncommitted files aren't touched, which keeps
   work-in-progress out of the installed program. The separate target
   directory is also never locked by a running Computer Link, which matters on
   Windows. A worktree already at the commit is left as it is, so an
   unchanged commit costs only cargo's freshness check.
   `release` is incremental, so a small edit doesn't recompile the whole crate. `release-update` inherits it and sets `debug = false`. The installed program's path comes from cargo's JSON `executable` field, under `target/update/build/release-update`. The first build there compiles dependencies from scratch.
   Before starting any automatic or background update build (background host
   self-update, remote `Request::Update`, automatic launcher build, or plain
   `cl`), the updater checks host headroom and competing work:
   - Available RAM must be at least 4,096 MiB (4 GiB), chosen from a measured
     `cargo build --profile release-update --locked --bin computer-link` peak
     of 2,355 MiB single-process `rustc` working set (4,954 MiB working set /
     5,747 MiB private across the full dependency tree) so a no-swap host keeps
     ~1.7 GiB of OS/SSH headroom. On Windows this is the smaller of free RAM
     and free commit, since allocations fail there once commit runs out even
     with RAM to spare. Background builds also cap `CARGO_BUILD_JOBS`
     when available RAM is below 8 GiB.
   - On Linux, `/proc/pressure/memory` must stay below `full avg10 >= 10%` and
     `some avg10 >= 25%`.
   - No competing Cargo build of this repository may be active (checked via
     non-blocking shared locks on existing `.cargo-lock` files in the main
     checkout, `target/t3-worktrees`, and linked worktrees, plus `/proc`
     inspection for `rustc --crate-name computer_link` or `cargo` in the repo
     on Linux).
   - The shared heavy-job lock (`ASSET_GALLERY_LOCK`, or
     `~/.local/share/Alterra/heavy.lock` when present) must not be held; when
     present, background builds hold that same lock for the build duration
     without creating a second lock file.
   - An automatic build by the background host or the launcher also waits until
     the newest commit is 30 minutes old, because commits land in bursts and
     every build but the last is thrown away. It stops waiting once the newest
     commit is 4 hours ahead of the running build. The host holds back its
     update requests to other computers for as long, unless it already runs
     that commit. `cl`, `cl update` and the launcher's button never wait for this.
   If any check fails, the build is postponed and retried later; `update.json`
   records `postponed` and `postponed_reason` without marking `failed`, and
   `cl health` / `Reply::UpdateHealth` and the launcher header control display
   the postponed state and reason. Explicit updates (`cl update` or clicking
   the launcher update button) still run, printing or logging a clear warning
   when memory is low.
4. Replace the running program and, on Linux, the per-user copy, then run
   `cl config` from it (below). A launcher that opened during the build
   starts its sessions from its own program path, so it notices the new file
   and restarts onto it once no session from it is open (below). Unix renames a copy
   over the old file. Windows renames the running `computer-link.exe` to `computer-link.exe.old`
   (or `.old-N` while an old copy still runs) and deletes those copies on a
   later update. The path stays the same, so the firewall rule, Path entry
   and Chrome registration still apply.
5. Start the new program with the same arguments and `COMPUTER_LINK_UPDATED_FROM` set
   (`exec` on Unix, wait-and-exit on Windows). The new process skips the
   update check.
6. Run `config::run` only when `COMPUTER_LINK_UPDATED_FROM` is set, with the same
   interactive defaults as `cl config`. That is the process `relaunch` started
   after an install. A check that installs nothing (already current, ahead,
   failed before, fetch error, or updates unavailable) opens the launcher
   without setup. Report setup errors, then open the launcher detached from
   the terminal, or restart the open one if it is idle (above). On Windows the
   waiting old process exits as soon as the launcher is ready.

The launcher's **Check for updates** (`gui/updates.rs`) runs the same steps
on background threads, in two calls. `update::check` takes the lock, fetches
and compares, and ignores `update.json` because the user asked. When a newer
commit is offered, the header button reads **Update to** that summary. A click
builds if the offer still matches the tracked upstream commit. Automatic scheduled checks
do not write Activity lines when the build is already current. When a newer
commit is offered, `update::install_from_launcher` builds it, sends each line
of cargo's stderr to the Activity log, and installs it without the
launcher-open check in step 4: the launcher itself is open. Once its session and transfer work finishes, it
starts the installed program as `cl restart` (`update::restart_launcher`).
Errors from a manual check or build are available as copyable details from
the update control. When an update is installed, new sessions must wait for
the restart.

Every install, from a terminal or the launcher, then runs `cl config` from
the installed program (`update::reconfigure`) with stdin closed, so
`Setup::can_ask` is false: it refreshes Computer Link's own per-user files (installed
copy, `cl` link, startup entry, Chrome companion, MCP registrations, Windows
Path), prints the system changes it would make, and never offers the host
restart. Its output goes to the terminal or the Activity log, and a
failure only warns. Without a terminal, setup's output goes to files and
setup gets 60 s (`SETUP_TIMEOUT`), because setup starts the phone power
service, which keeps running. On Windows a child is handed every
inheritable handle, so each program first stops its own standard handles
being inherited (`keep_std_handles` in `lib.rs`), and the job the update
puts setup in no longer kills what setup started once setup exits.

The launcher checks and builds updates by itself when automatic updates are
enabled (`gui/updates.rs`, `Watch`), because
autostart, the tray and the Chrome extension open it without a terminal, so
`on_launch` never runs for them. Every 3 s (`LOOK_EVERY`) it looks at its
program file and, with automatic updates enabled, the checkout's remote
branch. Builds can run while sessions are active.
Then it:

1. Restarts onto its program file if something replaced it
   (`update::Program` compares size, mtime and inode with what it saw at
   start; installs rename a complete file into place, so a changed file is
   ready to run). That covers `cl update` and `cl config` too, so the
   terminal update no longer refuses to install while a launcher is open.
   In the `Installed` state it waits for its open sessions and transfers to
   finish and refuses new ones. The new launcher opens without taking focus
   (`update::QUIET_START_ENV`, through `cl restart`) and minimized if the old one was.
2. Builds an offered commit as soon as it is known and `failed_before` is
   false. Builds started here run at low
   priority (`setpriority` 10 on Linux, `BELOW_NORMAL_PRIORITY_CLASS` on Windows, which
   cargo's compilers inherit), so a game started mid-build keeps the CPU. Windows does not use idle priority, which would pause the build whenever the desktop is busy. A commit named in `update.json` as failed waits for a click.
   On Windows the launcher has no console, so git, cargo and the
   post-update `cl config` start with `CREATE_NO_WINDOW`
   (`update::hide_console`); otherwise each would open a terminal window.
3. Starts `update::check` when `CHECK_EVERY` (10 minutes, same as the
   background host's upstream fetch) has passed or `update::remote_stamp`
   changed: the mtimes of `.git/refs/remotes/origin/<branch>` and
   `.git/packed-refs` in `COMPUTER_LINK_REPO`, which a push or pull in the
   clone updates. The stamp is re-read after each check so Computer Link's
   own fetch doesn't trigger another.
   Automatic results other than a newer commit, including fetch errors when
   offline, go to the Activity log only.

The managed host checks for an installed update in its accept loop. It counts
admitted connections before starting their workers and waits for them to
finish before choosing to restart. Long-lived screen previews and hardware
graphs reconnect after the restart and do not count as active work. The
listener stops accepting before it drains, then exits with the update exit
code. On Linux and macOS the supervisor releases its control socket and
execs the replacement. On Windows it drops the tray and starts the
replacement as a detached process. A foreground `cl host` can be restarted
manually.

### Updating another computer

A Tailscale probe appends the remote update capability after `RouteNote`.
Older hosts omit the flag, and older clients still read the build and route
extensions. The device row sends `Request::Update` to a capable host at the
probed port. The request uses the same Tailscale owner check as desktop
connections and is refused over LAN. The receiving host advertises and accepts
remote updates only when its automatic updates setting is on.

The request carries no update source or commit. The host fetches its own
configured upstream and holds the existing update lock through fetch, build,
install, per-user setup and the reply. Remote installs wait for
`update.lock` (same budget as a terminal update) so a concurrent local build
serializes instead of refusing immediately. It sends the installed commit,
already-current status, or a failure for the launcher's Activity log. An
optional flag on the already-current reply distinguishes an update waiting
for the host to restart. Lock waiting, fetching and Cargo attempts share
a 30-minute budget, and non-interactive
`cl config --keep-host` has a one-minute limit. Setup warnings go to the
host log. The viewer allows up to 32 minutes for the update exchange, and
the launcher defers its own automatic restart while waiting for the result.
The managed host waits until setup releases the update lock and its active
work finishes before switching versions. Hosts log the running build and
session ends, including clean viewer disconnects.

When a new commit appears on `origin/<branch>`, Computer Link also propagates
updates automatically across the tailnet. The background host (`host::propagate_updates`)
watches `update::remote_stamp` every 30 seconds and fetches upstream every
10 minutes (reading the local tracking ref if another update holds `update.lock`
so peers build in parallel). Whenever the upstream commit changes or a peer
comes online that has not been checked for that commit, it probes online owned
Tailscale hosts and sends `Request::Update` to each capable peer running a
different commit (`update::PeerUpdateTracker`), and updates itself in the
background (`update::install_for_host_auto`) during a session. The local
install reads the tracking ref under the update lock and reuses the fetch
from propagation. The log line is
`the host will restart`. A failed peer update (lock still busy, unreachable host, refused
install) applies the probe backoff and is tried again; only a successful
`Installed` / `Current` / `RestartPending` marks that peer done for the
upstream commit. When background hosting is off (such as on macOS or
client-only setups), the open launcher propagates the latest upstream commit
from `update::check` to online capable peers in the same way.

### Launching a program on another computer

`Request::Launch { program, args }` asks a Tailscale peer host to start a
program on its interactive desktop without waiting for exit. The host
validates an absolute path or a PATH name (no directories), spawns detached
in the hosting process environment, and replies `Reply::Launched` or
`Refused`. There is no LAN Launch variant. Agents use the MCP `launch_app`
tool, which prefers this request when the device is hosting and falls back
to SSH (`open` / `nohup`, or an interactive scheduled task on Windows).
`run_command` never opens a window there.

### Agent activity

Each computer logs only what its own agents send to `cl mcp`
(`mcp-commands.jsonl`), so a call an agent on one computer makes to another
is in the caller's log, not the target's. The launcher's **Agents** view
puts the picture back together: while it is open it reads this computer's
log and sends `Request::AgentActivity` to every hosting peer about every 4 s.
The host answers `Reply::AgentActivity` from `mcp::activity`, which reads the
last 1 MiB of its log and returns:

- `sessions`: `cl mcp` processes still running, found from each request
  line's `pid` and `client` and checked with `activity::is_computer_link`
  (the pid must still belong to a program named `computer-link`, `cl` or
  `ord`). Reading every request line, not only `initialize`, keeps a
  long session listed after its `initialize` scrolls out of the tail.
- `calls`: the newest 60 tool calls, each with the agent, the tool, its
  `device` argument and an `AgentOutcome` (`Running` while its process lives
  and no result is logged, `Done`, `Failed` with the exit code and error, or
  `NoAnswer`). Arguments keep JSON form with strings cut to 160 bytes and
  lists to 8 items, then the whole is cut to 600 bytes, so the reply fits in
  one `MAX_MESSAGE`.

For the selected computer the launcher lists calls made by agents there
(outgoing, or "here" when they act on it) and calls from any other computer's
log whose `device` matches one of its Tailscale names or addresses
(incoming). The request is Tailscale-only: the log holds whole command
lines, so it goes only to the same user's devices. Older hosts close the
connection on the unknown variant, which the view reports as needing an
update. Their calls to other computers still show up from the other side
when those computers' logs are read. `run_command` goes over SSH and never
reaches the target's host, so the caller's log is the only record of it.

## Old names

The project was called Open Remote Desktop (ORD). What crosses the network
keeps that spelling, so changing it would need every computer to update at
once: the ALPN `ord/1`, the certificate name `ord`, the `x-ord-power-agent`
header, the `.ord-` partial file prefix, and the phone panel's `ord-power-*`
browser storage keys. Nothing migrates installs from before the rename any
more.

## File transfer

Each file uses its own bidirectional QUIC stream, opened by the viewer. The
viewer writes `Upload { name, bytes }`, sends the file content, then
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
  from `--via` the way `client::connect` does. When the speed limit is
  unlimited (`transfer::speed_limit_bytes_per_sec().is_none()`) and `--via`
  allows the LAN, `transfer::open_routes_multi` (`client::open_lan_multi`)
  keeps up to two complementary LAN connections (wired Ethernet and Wi-Fi,
  preferring distinct remote NICs) using the pairing ticket on the primary
  connection and the reusable saved LAN key on the secondary connection. The
  host advertises `MultipathFeatures { striped: true }` as the second
  extension on `Reply::Files` (for both `Files`/`LanFiles` and
  `Sync`/`LanSync`). For files of 4 MB or more, the sender opens an
  `UploadMultipath::Primary { transfer_id }` control stream and one
  `UploadMultipath::Lane { transfer_id }` worker stream per connection; lanes
  pull 1 MB blocks from a shared work queue so faster links naturally carry
  more data. A written block has only reached QUIC, so when a lane drops, every
  block it never confirmed goes to the surviving connection again, on a new lane
  if its first one is already finished. Once all blocks are confirmed, the primary commits, the host
  hashes the assembled part file on disk for SHA-256 verification, and
  persists it. Smaller files in folder pushes round-robin across the open
  connections. Setting a speed limit keeps transfers on a single connection.

The launcher uses the same decimal representation for the displayed limit,
saved setting, and `--limit` argument for Send and Get. It preserves the
configured `f64` value because rounding a small positive limit to zero would
make the transfer unlimited.

A chosen `folder` is a path on the host. `~` and relative paths start at the
host's home folder, and it must already be a folder (`transfer::chosen_folder`);
the host never creates it. The `Reply::Files` answer carries the folder the
files will go to, so the sender sees it before sending anything. The launcher's remote browser browses with `Request::Folders { path }` over
Tailscale. The host answers `Reply::Folders(FolderList)` with a `FolderFiles`
extension appended (`write_msg_with`): `FolderList` carries subfolders (hidden
ones left out, cut short to fit one message) and shortcuts to home, Downloads,
received-files and mounted drives, and `FolderFiles` carries the non-hidden
regular files with their byte sizes. Older viewers ignore the extension and
older hosts omit it.

The host saves into a hidden temporary file in the received-files folder and
checks the length and the end of the stream. It then links the file into place
without replacing an existing name, adding ` (1)`, ` (2)`… before the
extension. It cleans the name first: path separators, characters that aren't
valid on Windows, trailing dots and Windows device names are replaced. A
stream that carries extra bytes is refused, and its temporary
file is deleted. Either side gives up after 30 seconds without progress, apart
from the waits for hashing described below.

### Large files and resuming

Resuming is negotiated without changing `proto::VERSION`. Messages may carry
an extension after their postcard body, inside the same frame
(`proto::write_msg_with` / `read_msg_with`). Older peers ignore it because
`postcard::from_bytes` stops at the end of the message it knows, and a reader
that gets no extension uses its default.

1. The host appends `FileFeatures { resume: true }` to `Reply::Files` and
   `Reply::Accepted`.
2. A sender that sees it appends `Some(UploadResume { key })` to `Upload`. The
   key is a hash of the file's absolute path, length and modification time
   (`transfer::file_key`). The sender then waits for
   `UploadReply::Resume { offset }` before sending bytes `offset..`.
3. Without the resume handshake, the sender streams the raw file bytes
   immediately after `Upload`.

Neither side may stay silent while it reads a long part from disk. The sender
starts on bytes `offset..` at once and hashes `0..offset` in the background
(`transfer::SendHash`). Older senders hash first, so the host allows extra time
before the first resumed byte. The sender allows the same extra time for the
host's answer, because the host hashes its part before `Resume`, and after a
multi-path commit before `Saved`. The extra time is one second per 5 MB of
file (`transfer::hash_wait`), at most an hour. It doesn't hide a lost
connection, which QUIC ends after 20 seconds without packets.

On the host (`transfer::Part`):

- A resumable part is `.ord-<id>.part` in the destination folder. `id` hashes
  the sending device, the key, the cleaned name and the length, so a changed
  file never continues an old part.
- Beside it, `.ord-<id>.resume` holds the checkpoint, in decimal. Every
  `CHECKPOINT` (128 MB) the host flushes its buffer and starts `sync_data` on
  a cloned handle in the background, and writes the checkpoint once that sync
  finishes. The record therefore never claims more than is durable, even
  after a power cut. A resume starts at the checkpoint, never at the file's
  length. Periodic syncing also keeps the final `sync_all` short, well within
  the sender's 60 s wait for `Saved`.
- When a resumable stream fails after writing anything, other than by
  sending extra bytes, the host checkpoints what it wrote and keeps the part.
  Otherwise it deletes the part. A success persists the part like a temporary
  file and removes the record.
- An in-process claim (`ACTIVE`) keeps two streams from writing one part. A
  new stream waits up to 30 s for the claim, because after a drop the sender
  may reconnect before the host has noticed the old stream is dead. If the
  wait runs out, it falls back to a fresh temporary file.
- Before receiving, the host reserves the rest of the file. On Linux it uses
  `fallocate`, falls back to a `statvfs` free-space check where `fallocate`
  is unsupported, and refuses files of 4 GB or more on FAT (`statfs`). On
  Windows, `set_len` allocates on NTFS/exFAT and fails on FAT32. Other systems
  skip the reservation, because extending a file on HFS+ writes zeros. Errors
  name a full disk or an oversized file in words.
- Each transfer into a folder first sweeps out `.ord-*.part` and
  `.ord-*.resume` files untouched for 7 days.

`transfer::Target::send` retries only when the connection itself closed and
the host supports resuming. It reconnects with backoff for up to 2 minutes
(`RECONNECT_FOR`), into the folder path the host reported, and logs the
`sending to …` line again so the launcher picks up a changed route. It gives
up after 5 drops in a row that made no progress (`RETRIES`). A stall on a
live connection is not retried. A session connection (files dropped on the
window) never reconnects, but the part is kept, so dropping the file again
continues it.

File connections use `net::Traffic::Files`, which allows 32 MB unacknowledged
(`net::FILES_SEND_WINDOW`) instead of the desktop's 1 MB. That window is what
caps a transfer over a high-latency Tailscale path, at about 1 MB per round
trip. The host's endpoint is built with the desktop transport, so once it has
accepted a file or sync connection (`Files`, `FilesTo`, `LanFiles`, `Sync`,
`LanSync`) it raises that connection's send window to the same 32 MB. Pulled
files and folder listings flow from the host, and would otherwise be capped
at 1 MB per round trip.

### Lossless compression

An uploader can append a compression flag after `Some(UploadResume { key })`.
For folder sync and downloads, the client appends the same flag to `SyncOp::Put`
or `SyncOp::Get`. The host acknowledges it with a flag on
`UploadReply::Resume`. Either flag defaults to false when absent, so older
peers still transfer raw bytes.

When agreed, the sender splits the remaining file into blocks of up to 256 KiB.
Each block starts with a little-endian 32-bit payload length. The top bit
indicates raw DEFLATE. The sender uses DEFLATE only when its payload plus the
header is smaller than the original block. The receiver bounds payload sizes
and verifies that each compressed block decodes to exactly the expected length
before writing it. File sizes, progress, and resume offsets count original
bytes. Resuming starts a new block at the saved offset, even if the previous
attempt used a different encoding.

### Content verification

Both single-file uploads (`Upload`) and folder pushes (`SyncOp::Put`) verify
that the saved file matches the original byte-for-byte via SHA-256:

- On the host, `transfer::Part` hashes any resumed prefix (`0..written`) on open
  and updates the SHA-256 context for every decoded chunk written to disk. On
  completion, the host appends `FileDigest { sha256: Some(digest) }` as an
  extension on `UploadReply::Saved`. Older senders ignore the trailing bytes,
  and newer senders treat an absent extension from an older host as
  `sha256: None`.
- Skipping already-transferred files: a sender that supports skipping appends a
  third `bool` extension (`can_skip`) to `Upload`. Before reserving space or
  opening a `Part`, the host checks whether `<folder>/<safe_name>` already
  exists with the same byte length; if so, it hashes that file and returns its
  `FileDigest` as a second extension on `UploadReply::Resume`. The sender hashes
  the local file and replies `1` to skip (returning `Saved` without transferring
  bytes or creating a numbered duplicate) or `0` to proceed with a normal upload
  (opening `Part` and saving as `name (1)`).
- On the sender, `transfer::stream_file` hashes every uncompressed chunk sent.
  When resuming, it hashes `0..offset` from the local file in the background,
  reads again from disk whatever was sent meanwhile, and goes back to hashing
  chunks as they are sent once it has caught up. It fails the transfer
  immediately if the host's `FileDigest` differs from the local SHA-256. With
  `cl send --verify` (or MCP `send_files` with `verify: true`), an older host
  that omits `FileDigest` is rejected, and if the local file's size or
  modification time changed mid-transfer it is re-hashed on disk to confirm it
  still matches.
- For folders sent with `cl send` (or MCP `send_files`), `sync::pass` skips
  files already present at the destination with matching size and modification
  time, and also compares SHA-256 via `SyncOp::Hash` before re-sending same-size
  files whose modification time differs. `sync::verify_push` then runs after the
  copy pass: it re-lists both sides, checks structural differences, compares
  SHA-256 digests of every file using `SyncOp::Hash` on the host and local disk
  reads on the sender, and automatically re-sends and re-verifies any missing or
  differing file (including files that had matching size and modification time).
  Extra items at the destination are logged as a warning by default and fail the
  transfer under `--verify`.

## Folder sync

`cl sync` mirrors a folder in one direction. The client always drives. It
lists both sides, decides what changes (`sync::plan`), and asks the host for
each change. The host only serves requests on the folder it agreed to.

The connection starts like a file connection. Over Tailscale it sends
`Request::Sync { folder, subfolder }`, and over the LAN, after `LanPair`, it
sends `Request::LanSync { ticket, folder, subfolder }`. The host resolves
`folder` as `transfer::chosen_folder` does (falling back to its received-files
folder), checks that `subfolder` is one plain name, and answers `Reply::Files`
with the whole path. `subfolder` doesn't need to exist yet, and the first write
creates it. The client splits its remote path into these two parts, so the
parent must exist but the last folder needn't. This works the same way for a
push and a pull, and a pull never creates a stray folder on the host. These
requests don't take the session slot.

Each operation is its own bidirectional stream that starts with a `SyncOp`:

- `List { exclude }` is answered with `SyncListing::Entries` chunks (about
  32 KB each, to stay under the 64 KB message limit), then
  `Done { incomplete }` or `Failed`. A missing folder lists as empty.
- `Put(SyncPut { path, bytes, modified, key })` reuses the resumable upload. The
  host opens `transfer::Part` beside the destination, answers
  `UploadReply::Resume { offset }`, receives the rest, and
  `Part::finish_replacing` sets the modification time and renames the part
  over the destination. Unlike `cl send`, this replaces the existing file.
- `Get { path, bytes, modified, offset }` is the reverse, for `--pull`. The
  host checks that the file still has the listed length and time, answers
  `Resume { offset }`, and streams the rest. The client writes it through the
  same `Part` machinery locally. Part ids include the host name and listed
  time, so a pull cut off partway resumes too.
- `MakeDir { path }` and `Delete { path, dir }` are answered with `Saved` or
  `Failed`. A folder is only deleted once it is empty, and the plan deletes
  contents first.
- `Stat { path }` inspects one file or folder under the root and answers with a
  single-entry `SyncListing::Entries` or `SyncListing::Failed`. `cl get` and the
  launcher's **Get files…** browser use it to distinguish files from folders,
  then download individual files via `SyncOp::Get` and `Part::finish` (keeping
  existing local files with numbered names) or folders via a pull pass without
  deletions.
- `Hash { path }` computes the SHA-256 digest of one regular file under the root
  (refusing links and folders) and answers `UploadReply::Saved` with a
  `FileDigest` extension, or `UploadReply::Failed`. Used by post-send folder
  verification to compare original and destination contents.

Paths are relative, use `/`, and are checked name by name on both sides
(`sync::rel_path`), with no `.`, `..`, separators or NUL. On Windows,
`is_valid_windows_name` enforces Windows filename rules (no forbidden
characters, reserved device names, or trailing dots/spaces, and UTF-16 length
<= 255) without rejecting valid leading spaces or long UTF-8 names. Sync and
file transfers share the device-name check, including the superscript digits
Windows recognizes in COM and LPT names. File transfers prefix reserved names
with an underscore. Listings skip links, and no write or delete goes through a
linked folder below the root
(`check_no_links`). `.ord-*.part`/`.resume` files are never listed, so they
are never synced or deleted.

Files count as unchanged when the length matches and the modification time is
equal to the millisecond. A whole-second time on either side matches within
2 s, for FAT and HFS+ (`same_time`). A file in the source that a folder at the
destination blocks is reported, and only replaced with `--delete`. A folder
replaces a file at the destination either way. Empty folders are created
explicitly; other folders appear as their files are copied in. Deletions
need `--delete`, are skipped for a pass whose source listing is incomplete,
and are refused when the source is empty while the destination isn't.

Copies and file deletions run up to eight at a time (striping across secondary
LAN + Wi-Fi paths when available for both pushes and pulls). Already-compressed
media and archive formats skip DEFLATE compression and stream in 1 MiB raw
chunks over BBR-paced QUIC windows, while compressible files still negotiate
per-chunk compression. If the connection drops, the pass ends and `sync_once`
reconnects (up to 2 minutes, 5 tries in a row without progress, as for
`cl send`) and runs a fresh pass, which skips what already arrived and resumes
the part that was cut off. `--watch` checks the source every 2 s (local) or
10 s (remote listing). It syncs when the source differs from the last synced
listing and has stayed the same across two looks, and does a full pass every
10 minutes, or 1 minute after a pass with failures.

In **Choose Monitor**, the numbered map and compact rows share the same
capture selection. Checkmarks indicate capture independently of the primary
display. On mutable hosts the user can drag panels to arrange them, expand
a row’s current mode for resolution and refresh, or open the presets menu.
The countdown and Keep/Undo controls remain above the scroll area.

The Screen card's **Transfers** tab (`src/gui/transfers.rs`) defaults to a
selection-first send flow for the sidebar's selected device (while keeping the
classic **Detailed** drop-zone layout available under **Settings → Files &
transfers → Transfers tab style**): pick files/folders, paste clipboard file
paths or plain text (staged as a small `.txt` file), or drop OS files onto the
window to stage items without starting a transfer. The drop area becomes a
scrollable list with sizes and individual remove buttons. Further drops append
to the list. **Send** on the selected device row runs `cl send` without
`--replace` (numbered copies, stop/resume and SHA-256 verification). This row
shows the remote folder, inline progress and disabled/Wake guidance. Route
information, speed limits and the local receive folder sit below it.
The destination picker and both file panes reserve breadcrumb space for the
current folder before adding ancestors. The picker clears any selection
hidden by its filter and disables saving while a path is being edited or loaded.
For browsing, downloading, replacing, and 1-to-1 folder
sync, **Browse and sync files** opens the two-pane split browser
(`src/gui/files/`). Each pane
lists the current folder independently, renders mounted drives on a dedicated
wrapped **Drives** row with an active-drive badge in the pane header, silently
refreshes mounted volumes on focus and periodically while idle, and uses the
existing Tailscale folder listing endpoint for the remote side (whose optional
modification-time extension follows `FolderFiles` and is omitted if the
response would exceed the frame limit; older hosts still supply names and
sizes). Each copy passes the current destination to `cl send --replace` or
`cl get --replace` (which atomically replace differing files via
`SyncOp::Put` / `SyncOp::Get` and skip identical ones instead of saving
numbered `(1)` duplicates). A Get with no chosen folder records
`transfer::folder()` on the queue row, and **Show** opens that folder when
the download finishes. Clicking **Sync** in the header immediately starts
`sync::sync_folders_1to1` in `FolderSyncMode::MergeBothWays` ("keep all files")
under `FolderCompareMode::NamesAndSizes`: it lists both folders once via
`SyncOp::List` (with the optional `SyncListingStamps` extension), copies missing
and differing-size files in both directions without deleting anything, treats
numbered names like `IMG (1).jpg` as ordinary files, skips comparison hashing
and post-sync verification, and synthesizes the resulting `FolderSyncAudit`
directly from the single pass (actual file transfers keep transfer integrity
checks and `.part` resumption). After each sync, Computer Link persists the
common-file baseline for that `(device, local_dir, remote_dir)` pair in
`folder-sync-state.json` (in `settings::data_dir()`) so later size conflicts
detect which side changed without relying on system clocks, falling back to
newer modification time when both sides changed or no baseline exists. Active
sync and verification tasks live on `Gui` (`FolderSyncState`) rather than on
`TwoPaneBrowser`, so clicking **Hide** lets the user navigate folders, switch
devices, or use other pages while a clickable `Syncing …%` pill tracks progress;
**Cancel** sets a cooperative `AtomicBool` so in-flight copies finish cleanly
before stopping, while closing the app aborts the task. **More…** next to
**Sync** exposes **Keep all files (merge both ways)** first, one-way **Mirror**
in either direction (with empty-source protection), and **Deep verify
(SHA-256)** (`FolderCompareMode::DeepHash`, bypassing cached hashes; unavailable
remote hashes on older peers never mark unverified files as identical, and
repairs from Deep verify use `FolderCompareMode::Standard` with `FolderSyncCache`
so content mismatches are repaired). The launcher
parses aggregate folder progress and ETA from the child process, alongside
launcher-only records for the source path, sampled file, and files confirmed in
the current pass.

### Scheduled backups

The launcher runs saved schedules created by earlier releases
(`src/gui/backups.rs`). A backup stores a device, a local folder,
the remote folder as `cl sync` takes it, an interval
(1 h, 6 h, 1 day or 1 week), the start time of the last run that finished with
no failures (`last_ok`), and the last outcome. The list lives in
`backups.json` in the data folder and is written whenever it changes, so
schedules survive restarts. Only the launcher writes it: a window opened for
one session does not run backups.

`Gui::logic` calls `run_backups`, so backups keep running while the window is
minimized (eframe calls `logic`, but not `ui`, while the window is hidden).
Every 5 s it looks for a backup that is due: its interval has passed since
`last_ok`, and a failed last try is at least 15 minutes old. A time in the
future, from a clock set back, counts as long ago. A due backup waits until its
device probes as hosting (ready or busy) on the remote port. A device missing
from a non-empty list, such as a typed address, is just tried. While a backup
waits, `run_backups` also refreshes the device list, because `ui` doesn't run
while the window is hidden.

Backups run one at a time. Unlike dropped folders, a backup runs inside the
launcher (`sync::once` on the launcher's runtime) rather than as a child
`cl sync`, so it gets a structured `Report` back. The job is a push with no deletions, using
the launcher's current route and remote port. A restart for an update does not
wait for a backup. Closing the launcher stops the one that is running.
`last_ok` is written only after a run with no failures, so the next schedule
runs it again.

## Coding agents (MCP)

`cl mcp` serves MCP over stdio with one JSON-RPC message per line and diagnostic
logs on stderr. `server/discover` advertises the server's identity, tool
capability, and supported protocol versions. Clients using `2026-07-28` put
their protocol version in each request's `_meta` and get a `complete` result
with server identity metadata. Discovery and tool-list results also include
the required cache fields with a zero lifetime. Requests with an unsupported
version in `_meta` receive `-32022` and the supported versions. Clients using
`2024-11-05` through `2025-11-25` negotiate with `initialize`, which returns the
requested version when supported and `2025-11-25` otherwise. Each `tools/call`
runs on its own thread, so a long transfer doesn't hold up `ping` or `tools/list`.
`notifications/cancelled` drops that call's future and sends no reply. Tool
execution failures come back as `isError` results for the agent to read. Tools that
return JSON write it compactly (`Reply::json`), because agents pay for
indentation in tokens. The CLI's `--json` output stays indented.

`mcp/log.rs` appends every request and notification to `mcp-commands.jsonl`
before acting on it, and its outcome before answering, so a call that hangs or
outlives its agent still leaves a line. The two lines share a `call` ID.
The agent name comes from per-request metadata or the legacy `initialize`
request. The log keeps arguments (up to 16 KiB), exit codes, and errors.
Each agent session is its own process, so appends and rotation hold a lock
file. A log that can't be written is a warning on stderr and never fails the
request. `cl mcp log` pairs the lines up and prints them.

Most tools add no new listener. `list_devices`, `send_files` and `sync_folder`
call the same code as `cl devices`, `cl send` and `cl sync`
(`client::survey`, `transfer::Target`, `sync::once`). `list_monitors` uses
`monitors::snapshot` (local `displays::report` or `client::probe`).
`start_session` starts a
detached `cl connect`, logs to a file, and waits up to 25 s for the
`connected to ` line or for the process to exit. `open_launcher` is
`launcher::open_detached`. `launch_app` sends `Request::Launch` when the
device is hosting, otherwise falls back to SSH (interactive trampoline on
Windows). When the host was asked but didn't answer (`LaunchError::Unknown`), it
doesn't fall back, which could start the program twice. Argument structs deny
unknown fields, so a misspelled `dry_run` is an error.

`run_command` resolves a device from the same owned, untagged computers that
`list_devices` surveys, then invokes OpenSSH with its Tailscale IP. SSH handles
host-key verification and user authentication. The command is passed as one
argument for the remote shell. PowerShell needs help on both ways
(`mcp/powershell.rs`). `shell: "powershell"` sends the script as
`-EncodedCommand`, or through standard input when it wouldn't fit in the 8191
characters `cmd.exe` takes. A command that is as a whole
`powershell -Command "…"` is taken apart and sent the same way, because
`cmd.exe` doesn't know `\"` and would read the script's pipes as its own.
Anything `cmd.exe` might have to act on (`&`, `%NAME%`, a pipe after the
closing quote) is left as it is. PowerShell writes CLIXML to a redirected error
stream; it is turned back into text and progress records are dropped. PowerShell
also exits with 1 when its last command merely found nothing, so exit code 1
with non-empty stdout and an empty, untruncated error stream isn't reported as a
failed tool call. The exit code still shows, with a hint; exit code 1 with no
output at all still reports a failed tool call so genuine silent failures aren't
hidden. `script_file` (`cl run --script`) reads the script on
the agent's computer. The connection
runs in batch mode without a PTY, and both output pipes are drained
concurrently, keeping the first 8 KiB and last 24 KiB of each. The login is
the caller's `user`, or else the one the launcher's Terminal saved for the
device (`settings::ssh_user`), or else OpenSSH's. `cl run` builds the same
command (`mcp/ssh.rs`) but inherits the terminal's input and output, and asks
for passwords and host keys only when there is a terminal. Nonzero SSH exits return the
exit code and captured output as a tool error. The deadline closes the local
SSH process and returns the output so far. Remote process lifetime after disconnect is controlled by the
host and command.

### Computer use

`computer_use_start` runs two programs from the user's Freefall install, both
children of `cl mcp` (or of the host, for another computer): its brain, on a
free loopback port, and its client, in background mode bound to one app
(`--private APP`). The brain normally asks a model what to do next. Here its
provider is `openai-compatible` at a loopback address that `cl mcp` itself
serves (`computer_use::relay`), so each prompt (screenshot, numbered elements)
becomes a tool result and the agent's next `computer_use_step` is the model's
reply. The brain's safety gate, the client's app binding and Esc twice all
stay in force, and no other model provider is involved. Freefall's own MCP
server isn't used, because on Linux and Windows it can only do dry runs.

- The relay needs a random bearer token that only the brain gets. The brain and
  client prove to each other that they come from the same launch with
  Freefall's owner token. `FREEFALL_*` variables from the environment are
  dropped, since they can name a remote pointer service.
- Freefall reads the request text as the user's words: it runs short ones
  itself and skips some confirmations. It always gets the same neutral
  sentence (`REQUEST`), never the agent's words.
- The client can't ask the user anything in this mode, so it denies what the
  gate wants confirmed.
- The brain's stdin is a pipe from its parent. It interrupts itself when that
  closes, so nothing keeps running after a crash.
- `Settings::computer_use_apps` lists the allowed apps, `*` for all. `Desk`
  checks it on the computer being controlled.
- The AppImage is unpacked once per version, because it can only start its
  programs on a fixed port and its Python starts slowly from the mounted image.

`Request::ComputerUse` (Tailscale only, like `Launch`) opens a connection for
one agent. After `Reply::ComputerUse` its stream carries tool calls and answers
as length-prefixed JSON, since screenshots don't fit `proto::MAX_MESSAGE`. The
host runs them in its own process, which is on the interactive desktop. When
the connection closes, the task ends.

`cl config` registers the server (`agents.rs`). For Claude Code it uses `claude
mcp add --scope user`, because Claude Code keeps rewriting `~/.claude.json`
while it runs. For Codex it edits `config.toml` with `toml_edit`, which keeps
the rest of the file, and replaces it atomically. An entry counts as Computer Link's only
when its command is a program named `computer-link`. Any other entry with the
name is left alone, both when registering and on `cl uninstall`.

## Access control

- The host listens on every IPv4 address. Connections from LAN addresses need
  a single-use ticket or a saved LAN key, both issued over Tailscale (see
  Connection). Other non-Tailscale addresses are refused.
- Before the QUIC handshake on a Tailscale address, the host runs `tailscale
  whois` on the source address and refuses the connection unless the device is
  untagged and signed in as the host's own user. The connection must also
  have been sent to the host's own Tailscale address (`Incoming::local_ip`),
  so a Tailscale source address forged on the LAN is refused before `whois`.
  A successful `whois` answer is kept for 30 seconds per source address
  (`tailnet::Authorized`), so a device's probe, preview, load and session
  connections in a row cost one lookup. Connections that arrive while a
  lookup for the same source address and owner is still running wait for
  that one answer instead of starting their own, so a burst costs one
  `whois` and holds no extra Tailscale processes. Failures are never kept: a
  failed, timed-out or cancelled lookup refuses every connection waiting on
  it, and the next connection looks up again. The cache is cleared whenever
  the host's own Tailscale identity changes and after each once-a-minute
  pass that revokes departed devices' LAN keys. A clear also detaches any
  running lookup: its answer is neither kept nor given to connections that
  arrive after the clear.
- On Linux with ufw on, `cl config` checks that ufw lets UDP and TCP on the
  port in on `tailscale0` and UDP in from each LAN subnet, with one reader of
  `ufw status verbose` for all three (`config::linux::verdicts`), and offers
  rules only for traffic that reader says ufw blocks. It never reports
  blocked traffic as allowed: rules it can't place count against, not for.
- The client connects only to Tailscale addresses (100.64.0.0/10,
  fd7a:115c:a1e0::/48) of untagged devices signed in as its own Tailscale user
  (`client::resolve`, `Status::owns`), and accepts the host's self-signed
  certificate.
  WireGuard authenticates both ends, so TLS here only carries QUIC.
  On a LAN path the client instead pins the certificate it received over
  Tailscale, either just now or when it saved the pairing.
- File and sync connections pass the same checks. A sync connection can read
  files in the folder it named (`--pull`), as well as replace and, with
  `--delete`, remove them, so it trusts the other device as much as `cl send`
  does, plus read access to that folder.

## Compute pool load guard and resource efficiency

- **Bounded runtimes and lazy MCP:** `background-host`, `power-agent`, and
  short-lived CLI commands use a single-threaded Tokio runtime instead of
  spawning one worker per CPU core. The launcher GUI, desktop client, file
  transfers, and pool commands cap Tokio to 2 workers with a 10 s blocking-thread
  keep-alive. `cl mcp` answers synchronous methods (`initialize`, `tools/list`,
  `ping`, `resources/list`) on the stdin thread with zero Tokio workers and
  lazily starts a 1-worker runtime only when `tools/call` arrives.
- **Isolated launcher codec probe:** the launcher reads cached codec metadata
  and invokes a hidden one-shot `computer-link probe-codecs` child process on
  demand when Settings or Advanced codec menus are opened, keeping GStreamer
  plugin registries out of the launcher's long-lived address space.
- **Cross-process Tailscale and settings caches:** `tailnet::status_cached`,
  `tailnet::local_status_cached`, and `tailnet::prefs_cached` share atomic
  on-disk caches across `host`, `power-agent`, and `gui`, while
  `Settings::read_cached()` skips re-parsing `host.json` when its mtime and size
  are unchanged.
- **Built-in two-PC load guard (`src/pool/guard.rs`):** runs inside `host --managed`
  (5 s idle / 2 s active ticks) with no extra daemon. Tracks raw free RAM/VRAM,
  unmaterialized running and waiting job reservations (`effective_ram_free_mib`),
  and grouped non-pool heavy processes (`blender`, `python`, `unreal`, `cargo`,
  `bob` — report-only, never killed or paused). Under sustained low RAM
  (Ubuntu 16 GB: warn < 3 GiB, act < 1.5 GiB; Room-PC 32 GB: warn < 4 GiB,
  act < 2.5 GiB), the guard holds new pool jobs and pauses the lowest-priority
  pool-started job (`SIGSTOP` to `-pgid` on Unix, `NtSuspendProcess` on Windows),
  resuming one at a time with hysteresis once RAM recovers. Pool jobs apply hard
  per-job memory caps (`systemd-run --user --scope -p MemoryMax=... -p MemorySwapMax=0`
  on Linux; `JOB_OBJECT_LIMIT_JOB_MEMORY` Job Objects on Windows) and coordinate
  through `~/.local/share/Alterra/heavy.lock` and `active-jobs/*.json`.
  Between ticks it remembers which `_runs/*.json` files are finished (by name,
  mtime and size), so it reads only new, changed and unfinished ones.
  `Request::PoolGuard` / `Reply::PoolGuard` (appended at the end of `src/proto.rs`)
  exposes live guard snapshots to `cl pool status`, `cl pool watch`, MCP
  `pool_status`/`pool_watch`, and the launcher's Agents view over authenticated
  Tailscale QUIC.
- `pool::gather_status` surveys only the devices of enabled, non-excluded workers,
  at the same time as it asks those workers for their readings. The survey still
  decides: a device it finds offline has its readings dropped, and one that only
  it finds online is asked afterwards.

## Compute pool jobs

`src/pool/` runs single commands on this computer or a pool worker. `exec.rs`
holds target choice, input staging and `pool run`/`map`; `jobs.rs` holds
detached jobs (`submit`, `jobs`, `logs`, `wait`, `cancel`); `guard.rs` the load
guard; `dag.rs` pipelines. A worker with `uses_worker_script` runs jobs through
`scripts/render-offload/render-worker.py`, which `render-offload deploy-worker`
installs as `~/.local/bin/render-worker.py` there.

- **Local scheduling.** Native foreground, detached and map jobs use one shared
  `heavy.lock` on macOS and with a nonempty `ASSET_GALLERY_LOCK`. Windows and
  Linux machines have one CPU and one GPU lane and two heavy slots, whatever
  their memory. The size of the machine used to decide this: a 16 GB worker
  ran one job at a time, and on 2026-12-28 its jobs waited 4630 s in the queue
  for 2896 s of work, and up to 23 minutes for a 47 s render, while 11 GB of
  RAM and VRAM were free. What the jobs reserve decides now (see
  Reservations). Auto selects GPU for a VRAM reservation or whole-GPU
  request. An explicit CPU job can reserve VRAM, but a whole-GPU request
  always takes the GPU lane when locks are enabled. Native waiters in the
  same lane sort by descending priority, arrival time and run ID.
  Cancellation, participation and the original deadline apply throughout the
  wait.
- **Shared worker slots.** The two slots are the Python worker's `heavy.lock`
  and `heavy-1.lock`. A native GPU job holds `gpu.lock` and `heavy.lock`, or
  `heavy-1.lock` alone when the first slot is taken. A native CPU job holds
  `cpu.lock` and occupies the second slot. A whole-GPU job also claims the
  second slot. Only a CPU job without VRAM and an exclusive native capture
  may share that lock with each other. So two GPU jobs, or a GPU job and a
  CPU job, run at once, and a third heavy job waits. Older Python workers
  require an exclusive lock on each slot they use. No attempt retains a
  partial set of locks while it waits.
- **Second slot.** A second native GPU job starts only when admission finds
  room for its reservations, and never on a card whose memory cannot be
  measured while another job reserves VRAM. The Python worker has no
  reservation accounting, so it asks each time the second slot looks free
  (`second_heavy_slot_fits`, at most every 2 s): 8 GiB of RAM free, the job
  in the first slot has published what it reserves, the card has the job's
  `reserved_vram_mib` free (at least 4200 MiB), and the card's total minus
  every running job's reservation still covers it. A card that cannot be
  measured is shared only by a job that asks with `gpu_slots: 2`. A job that
  reserves no VRAM skips the card checks. A job refused after it got a slot
  retries once a second instead of five times, because each try reads every
  process.
- **Reservations.** A job queued for a lane consumes no RAM, VRAM or GPU
  exclusivity. Under `pool-launch.lock`, native admission reads current
  reservations and available RAM, honors the monitor's pressure hold, and
  publishes a starting reservation only if the job fits. Failed attempts
  release all locks before sleeping. The starter publishes its active record
  before retiring its reservation. The next admission reads waiting records
  before active records and counts each run once, even between monitor ticks.
- **Participation** is per account on the executing computer. The launcher and
  `cl pool participation [off|on]` use `src/pool/participation.rs`. They atomically
  replace `~/.local/share/Alterra/pool-participation.json` with an `enabled`
  boolean and an increasing `generation`. Missing means enabled at generation 0
  for compatibility. Unreadable or malformed records close admission. Neither
  hosting nor the submitting computer's `pool.json` owns this setting.
- **Drain on disable.** Queued jobs keep the generation they joined, including
  across the detached supervisor handoff. Lock and memory waits check it.
  Immediately before spawn, the worker checks it again under `pool-launch.lock`
  (flock on Unix, overlapping byte locks on Windows). Changing participation
  takes the same lock. A queued job that misses an off/on cycle fails without
  running. A command that already started keeps its normal supervision.
  The switch never signals processes or changes memory-pressure enforcement.
  Native jobs hold a shared `pool-running.lock` through finalization. Python
  publishes its active record under the launch lock and removes it after
  saving the log and terminal state. The launcher checks these directly,
  including the live supervisor while output is finalized. It withholds
  the pack-up message for an outdated worker or an active host transfer.
  Result collection remains possible while off and can happen later.
- **Routing.** The host overlays fresh `pool_enabled` on cached guard JSON,
  also setting `holding_new_jobs` for older clients. Worker status supplies
  the same flag when the guard is old or unavailable. Off nodes stay online
  for status, logs and results. Explicit dispatch, auto selection (including
  busy fallbacks) and split maps exclude them. For known direct commands,
  auto and map also consult the Python worker's tool inventory. Staged scripts
  and arbitrary commands can still run. Updated Unix peers without Python
  use `cl pool worker-exec` to supervise the staged command. An older bare
  shell fallback is allowed only in the absence of a participation file.
- **Remote macOS workers.** The Python worker reads `vm_stat` and `hw.memsize`
  using the same accounting as `src/hardware.rs`. Apple silicon reports the
  chip name without a second VRAM budget. CPU and GPU jobs share `heavy.lock`
  unless the caller requests `--lock none`. Under the lock the worker waits
  for the larger of the job minimum and reserved RAM plus 3072 MiB. A canceled
  or expired wait never starts the command. It passes the smaller of the requested
  limit (when set) and available RAM minus 3072 MiB to `taskpolicy -m` at launch.
  `taskpolicy -b -c utility` applies background scheduling to the command and
  children. This is a launch-time budget, not a GPU utilization limit.
  Direct Blender commands default to half the logical CPUs, respect an explicit
  thread count and select Metal through the Cycles hook unless
  `RENDER_OFFLOAD_CPU=1`. Native Mac jobs use the same background priority,
  desktop headroom and Blender thread default. The Cycles hook is Python-only.
- **Folders of a job on the worker** (`~/cl-renders/<job>/`):
  `in/` is kept between runs, so syncs and builds stay incremental;
  `runs/<run_id>/out` is that run's `{out}`, and nothing else writes to it;
  `runs/<run_id>/in_stage` exists only when the run arrived while another run
  with the same job name was live. A spec without `out_subdir` comes from a
  client that predates this layout and still gets `<job>/out`.
- **Staging order.** `prepare-stage <job> <run_id>` answers in one round trip
  with the folders to use. Under a short `.stage.lock` it checks whether the
  job is busy (a running or queued run, a held `.job.lock`, or another run's
  reservation in `.staging/` younger than 15 minutes) and leaves its own
  reservation. A busy job gets `mode: staged`: the client syncs into
  `in_stage`, and the worker moves those files into `in/` only after it has
  taken `.job.lock`, so a waiting run never changes the inputs of the running
  one. `pool map` passes `--direct`, because its chunks share one upload.
  Staged mode uploads every input again; scripts that must avoid that keep
  serialising their own runs (the Unreal helper already does, with `flock`).
- **Changed inputs.** `cl sync --fresh-mtime` (always used for `--sync-in`)
  stamps each file it sends with the newer of this computer's and the worker's
  clock instead of the source's modified time. Build tools on the worker
  compare a source's time with their last output; a source edited before that
  output was made, for example in another checkout, would otherwise look
  unchanged. Because the times then differ on purpose, the client remembers
  what it sent in `~/.cache/computer-link/sync-times/<id>.json` (size and time
  on both sides) and skips files that still match. `--checksum` adds the
  SHA-256 pass of `cl sync --verify`.
- **Run records.** The worker writes `_runs/<run_id>.json` (status, owner,
  command, `out_rel`, `error`) and `active-jobs/<run_id>.json` while the
  command runs. Statuses: `queued`, `running`, then `done`, `failed`,
  `canceled`, `timed_out` or `lost`. `job-status` for an id it does not have
  answers `not_found`; `wait` treats only that as an unknown run. This
  computer keeps `~/.cache/computer-link/pool-submits/<run_id>.json` (worker,
  owner, `--out`, `out_rel`), which lets `pool wait` collect without `--out`
  and `pool jobs` list result files with absolute paths. Local detached runs
  keep their state in `~/.cache/computer-link/pool-runs/`; a `queued` or
  `waiting` run whose supervisor process is gone is reported `lost`.
- **Finding queued runs.** The worker looks for queued runs several times per
  job and every 250 ms while it waits for a lane, and finished records stay in
  `_runs/` until `prune` removes them. `_runs/settled-runs.index` remembers the
  name, modified time and size of records that were read and are not queued, so
  only new or changed records are opened. The records decide: one that changes,
  such as a run queued again under the same id, is read again. The index can be
  deleted at any time, and older worker scripts ignore it.
- **Time limits.** `timeout_secs` in the spec is enforced by the worker itself
  (Job Object on Windows, process group on Unix), so the job ends even when
  the client is gone. `wait_lock` is the queue wait: 300 s for `run`, 86400 s
  for `submit`.
- **Output reading.** The worker reads the command's output as UTF-8 with
  replacement, reconfigures its own stdio to UTF-8, is started with
  `py -3 -X utf8`, and keeps draining the pipe if writing to its own stdout
  fails. A job can therefore not block on a full pipe because of the console
  code page.
- **Target `auto`.** `is_remote_only_in_auto` keeps render, bake and Unreal
  jobs off a local computer with 18 GB of memory or less: they go to an online
  remote worker and queue there, or the call fails. Other kinds still fall
  back to the local computer when the load guard admits them.
- **No Blender pooling/fan-out.** Single Blender jobs delegate normally via
  `run_single`, `submit`, single-command pipeline stages, and `render-offload blender`.
  Multi-machine pooling (`exec::run_map`, `dag::validate_dag` on `map` tasks,
  `render-offload blender --split`, `render-offload map`, and `render-offload batch`)
  rejects Blender workloads detected by `is_blender_job` (explicit `--kind blender`,
  `blender`/`{blender}`/`blender-<ver>`/`blender-launcher` commands, `.blend`
  arguments or staged files, or `bpy.ops.` expressions).
- **Cancel.** `cancel_job` first lists live runs on every machine. A run id
  cancels that run. A job name cancels only when one live run has it;
  otherwise the report is `ambiguous` with the matching runs and their owners.

## Next steps

See the [automatic background hosting spec and acceptance checks](always-on-hosting.md).

1. Test between two real machines, starting with Room-PC (Windows), first as a
   client of the Linux host, then as a host.
2. Build and fix the Windows path; check `d3d11screencapturesrc` and extended
   scan codes with `SendInput`.
3. Measure end-to-end latency (glass to glass) and tune NVENC and the send
   window for the game profile.
4. Draw the pointer on the viewer for Windows and macOS hosts too.
5. Wayland portal capture.
6. Two-way folder sync, which needs a record of the last synced state on
   each side to tell deletions from additions and to detect conflicts.

## Known limits

- Latency will trail Moonlight until the pacer's thresholds have been tuned on
  real networks. A lost packet still holds back the frames after it for one
  retransmit, since they depend on it.
- Queueing delay is measured against the least-delayed frame of the last 10 to
  20 seconds. A queue that is already standing when the session starts counts
  as zero until a less-delayed frame arrives. Only the stale-frame rule (80 ms
  plus a round trip) catches it before then.
- Bitrate changes during a session haven't been tried on real hardware.
  `gst-inspect-1.0` lists `nvh264enc` and `x264enc`'s bitrate as changeable
  while playing. VA-API, Quick Sync, AMF, Media Foundation, VideoToolbox,
  Vulkan and OpenH264 haven't been checked. The host logs, at
  debug level, any property an encoder ignored.
- The viewer reads each stream's kind byte in order. If the first packet of a
  frame's stream is lost, the pointer-shape stream (opened once, at the start)
  and later frames wait one retransmit for it.
- Until a monitor is chosen, a Linux host streams the whole X screen. Wayland
  capture is not done.
- Login screens, Windows administrator (UAC) prompts and Wayland need extra
  work. The input helper covers windows that already run as administrator, not
  the UAC prompt itself.
- macOS hosting requires Screen Recording and Accessibility permissions.
- Simulated wheel clicks (for example from `xdotool`) scroll twice because winit
  reports both press and release; real mouse wheels are unaffected.
