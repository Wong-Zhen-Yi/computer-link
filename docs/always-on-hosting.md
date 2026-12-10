# Automatic background hosting

Status — Implemented for macOS (LaunchAgent), Linux X11 (XDG autostart) and
Windows (Startup apps). Two-device physical acceptance is pending.

## Goal

Every supported Computer Link installation hosts by default. After the user signs in to
their desktop, their other authorized Tailscale devices can connect without
anyone opening Computer Link on the host. The host keeps a lightweight listener running
and starts the desktop capture, encoding, audio and input pipeline only when
an authorized device requests a remote desktop session. The same listener
accepts file transfers over the LAN or Tailscale.

Startup means desktop sign-in after boot because Computer Link captures and controls the
signed-in desktop. The listener can stay up while that desktop is locked and
can report an unavailable desktop when the OS prevents capture. Pre-login
access, control of protected system screens, wake from sleep and Wayland
capture are outside this spec.

## Installation and controls

- A supported install or upgrade enables hosting at sign-in by default for
  the installing user and starts the host immediately if their supported
  desktop session is running. Preserve any explicit opt-out on upgrade. For
  source builds, provide a documented install step that registers startup.
- Startup runs the host in the signed-in user's session with no launcher
  window or console. Register a stable executable path and ensure it can find
  Tailscale and its runtime dependencies from the login environment.
- The launcher shows whether startup hosting is enabled and whether the host is
  waiting for Tailscale, ready, serving a session, stopped or blocked by an
  error. Closing the launcher leaves hosting running. Opening it again shows
  the existing host and its status. Use a local control channel restricted to
  the owning OS account for status and management.
- An explicit **Stop hosting** ends desktop sessions and file transfers and
  stops the listener for the current login. An explicit **Start hosting**
  resumes it.
  Turning off **Host at sign-in** also stops the managed host and persists
  across logins. Respect OS-level startup and permission settings and show
  when they prevent startup. Uninstall removes Computer Link's startup registration.
  Phone power is served by a separate process and remains available when
  desktop hosting is stopped.
- Keep `cl host` available for foreground use. Coordinate automatic,
  launcher and CLI starts so only one host owns the configured port per
  machine. If Computer Link already owns it, report the existing host. If another
  application owns it, report the conflict and retain the configured port.
  Preserve the saved host port and encoder preference when upgrading.

| Platform | Startup mechanism |
| --- | --- |
| Linux (X11) | Per-user XDG autostart in the graphical session. Inherit the desktop's X11 and audio environment. [XDG Autostart specification](https://specifications.freedesktop.org/autostart/latest/) |
| Windows | Per-user `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value, so Computer Link appears in Task Manager's Startup apps where the user can turn it off (`Explorer\StartupApproved\Run`, which Computer Link reads and clears when Host at sign-in is turned on). Runs in the interactive session with standard user privileges and shows a notification-area icon while hosting. The one value also starts the phone power service, so it stays registered while Host at sign-in is off and Computer Link appears once in Startup apps. Chosen over a Task Scheduler task, which Task Manager doesn't list. |
| macOS | Per-user `Aqua` LaunchAgents (`~/Library/LaunchAgents/com.computer-link.host.plist` with `ProcessType=Interactive` so App Nap never throttles gaming capture, and `com.computer-link.power.plist` for independent phone power), running the stable installed binary under `~/Library/Application Support/computer-link/bin/computer-link` so Screen Recording and Accessibility grants persist across updates. |

## Host lifecycle

1. **Wait for Tailscale.** Start even if Tailscale is still coming up. Bind
   only to the local Tailscale IPv4 address, on the configured UDP port
   (47820 by default). Recover automatically when Tailscale returns after a
   restart, network change or resume. If the tailnet identity or bind address
   changes, close the old listener and its sessions before rebinding. Prefer
   change notifications where available. Retry with backoff capped at 30
   seconds so a host waiting on Tailscale can recover promptly.
2. **Listen.** Wait on network and lifecycle events. Keep the existing
   same-user, untagged Tailscale device rule. Resolve source identity before
   accepting the QUIC handshake and refuse connections if verification fails.
   Answer discovery probes from listener state. Cap the time and concurrency
   spent on authorization and incomplete handshakes so repeated attempts
   cannot keep spawning work indefinitely.
3. **Start a desktop session.** Initialize the desktop media pipeline only after
   an authorized, protocol-compatible peer requests a session and takes the
   single session slot. Then start capture, encoding, audio and input handling
   for that session. Probes and refused connections take no session slot and
   start no media. If startup fails because the desktop, permissions or encoder
   are unavailable, return an actionable reason and release the slot so the
   next request can try again. Return an acceptance or a refusal within the
   client's current 15-second reply timeout, including initialization and
   encoder fallback.
4. **Return to listening.** On disconnect, timeout, startup failure or stream
   failure, stop the pipelines, release capture devices and encoder handles,
   release any held inputs and end session workers before clearing the busy
   flag. The listener stays available for the next request. Ending the desktop
   session stops both hosting and streaming. Restart the managed host after
   an unexpected process exit while enabled, with backoff for repeated failures.

## Shared Work and Game preset

Use one default **Work / Game** preset in the launcher. Both uses get the
current Game streaming settings and the same low-latency tuning for the
selected encoder.

| Setting | Work / Game |
| --- | --- |
| Capture frame rate | Up to 60 fps |
| H.264 target bitrate | 30 Mbit/s |
| Opus target bitrate, where desktop audio is available | 128 kbit/s |
| Host frame age limit | 80 ms |
| Client playback | Immediate, with no added playout buffer |

Both `cl connect --profile work` and `cl connect --profile game` select the
shared preset. Existing saved Work and Game choices map to it. Preserve both
profile values on the wire for compatibility. Updated hosts apply the shared
settings to either value, and updated clients request the existing `game`
value so older hosts also select their 60 fps preset. Mouse capture starts off
and can be toggled with Ctrl+Alt+G.

## Idle resource targets

- While idle, run only the background host and any supervision process
  required by the platform. Keep capture, codec discovery, desktop audio,
  input injection, GUI rendering and outbound discovery scans dormant. The
  host's main loop blocks while waiting for work.
- Background clipboard sync polls about once a second (interactive desktop
  sessions still poll every 150 ms). Host update look wakes about every
  30 seconds; fetch and peer scan stay on their longer intervals. The
  Windows tray supervisor timer wakes about once a second.
- On each supported platform, a release build ready to accept connections
  must average at most 0.5% of one logical CPU core and use at most 50 MiB
  of private resident memory across Computer Link background processes during a
  10-minute idle measurement with no clients or probes. Record the platform,
  hardware and measurement tool. Exclude the OS and Tailscale from that budget.
- After the last desktop session or file transfer ends, return to that budget
  within five seconds of the host processing the stop, disconnect or timeout.
  Across ten connect and disconnect cycles, confirm that no capture, encoding,
  input or file-transfer resources accumulate.

## Acceptance checks

| Scenario | Expected result |
| --- | --- |
| Install, reboot and sign in on each supported OS | With the launcher unopened, another authorized machine discovers the host and can start a session as soon as the desktop, permissions and Tailscale are ready. |
| Open and close the launcher during an incoming session | The existing host and incoming session keep running. Reopening the launcher shows the same session. |
| Probe from an authorized peer, then attempt from a disallowed peer | The authorized probe returns status without initializing media. The disallowed peer is refused and no media starts. The port is unreachable over the ordinary LAN address. |
| Start before Tailscale is ready, then restart Tailscale and suspend/resume | The listener becomes reachable again automatically once the desktop and Tailscale are ready. |
| Disconnect normally, terminate the client abruptly, and force a capture failure | The host returns to the idle budget after detecting the end, and the next authorized client can connect. A second client is refused while the first holds the slot. |
| Attempt to connect while the desktop is inaccessible | The host reports why the session cannot start, releases the slot, and accepts a later request once the desktop is available. |
| Connect with the default preset and both CLI profile names | All three use identical capture, encoder, audio and playback settings. The mouse starts uncaptured and Ctrl+Alt+G toggles capture. An older client can still request either wire value from an updated host. |
| Start from the launcher and CLI while the startup host is running | Only one listener owns the port. Existing port and encoder preferences still apply. |
| Stop for this login, opt out, then upgrade and reboot | A temporary stop lasts through the current login. An explicit opt-out survives upgrade and reboot, and re-enabling restores automatic hosting. |
| Terminate the managed host unexpectedly, then sign out or uninstall | The host recovers after an unexpected exit. Sign-out ends the host, and uninstall removes its startup registration. |

Verify streaming and startup on two physical machines before marking a platform
supported. The existing Linux X11 path is the first verification target.

## Linux verification

The local tests used Ubuntu 26.04.1 LTS on an AMD Ryzen 5 5600 with a virtual
X11 desktop. Both sides connected through the machine's Tailscale IPv4 address.

- The installer migrated the saved UDP port and encoder. A subsequent install
  retained the startup opt-out. Uninstall removed the startup entry.
- The launcher stopped and resumed hosting, and its sign-in switch stopped
  hosting when cleared and resumed it when set. Closing the launcher left
  the host running. Ending the X11 session stopped the managed host.
- A killed host process restarted, and a conflicting UDP bind was reported
  and resolved on the configured port once it became available.
- Ten desktop connect/disconnect cycles alternated the Work and Game wire
  values. Both received 60 fps settings. A second desktop was refused while
  the first held the slot.

After the tenth disconnect, the supervisor and host used **17.88 MiB** of
private resident memory. Over the following **600 seconds** with no clients or
probes, the release build averaged **0.005% of one logical CPU core** and
peaked at **17.88 MiB** of private resident memory. The run used Linux
7.0.0-44-generic and the x264 encoder. A Python sampler read CPU ticks from
`/proc/<pid>/stat` and combined private clean and dirty resident memory from
`/proc/<pid>/smaps_rollup` across both Computer Link processes every five seconds.

The remaining acceptance checks need physical devices, including reboot and
sign-in, lock and resume, and a Tailscale restart. Windows Task Scheduler and
macOS Service Management registration remain to be implemented and verified.
