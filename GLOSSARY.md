# Glossary

Settled domain terms for Computer Link, used across code, proposals, and tests.

## Streaming telemetry

- **Host timing** (`telemetry::host::HostTiming`): The host-side module that tracks each video frame from capture (`cap.src`) through conversion (`enc.sink`), encoding (`appsink`), host queue wait, and QUIC send-window wait (`framelink::Sender`), alongside host drop counts, `Pacer` adaptation diagnostics, and 5-second summaries.
- **Viewer telemetry** (`telemetry::viewer::ViewerTelemetry`): The viewer-side module that aggregates frame rates, arrival jitter, stage distributions (`encode`, `host_queue`, `transfer`, `reorder`, `decode`), skip and drop counts, audio PLC and burst-trim counters, and per-window QUIC path deltas.
- **Stage distribution** (`telemetry::StageDistribution`): A bounded per-window sample collector that computes average, `p50`, `p95`, `p99`, and maximum durations in milliseconds for one latency stage.
- **Sliding minimum** (`telemetry::SlidingMin`): A two-bucket 10-to-20-second sliding minimum tracker shared by `client::Playout` and `pacer::Receiver` so relative delay estimates track clock drift without climbing.
- **Host timings header** (`proto::HostTimings`): The 8-byte wire suffix (`encode_us`, `queue_us`) appended to every video frame header when `MediaFeatures::timings` is negotiated. `encode_us == 0` (`HostTimings::UNKNOWN_ENCODE_US`) marks an unmatched capture PTS while keeping wire framing aligned.
- **Performance reporter** (`performance::PerformanceReporter`): Non-blocking background worker that writes `performance.jsonl` with contention-safe lock retries and forwards samples over a reused Tailscale QUIC connection.
- **Session context** (`performance::SessionContext`): Non-identifying technical metadata (`profile`, `route`, `encoder`, `decoder`, `resolution`, `viewer_os`) attached to performance samples without wall-clock timestamps, session IDs, or peer/user identities.
- **Stats HUD** (`client::stats_hud::StatsHud`): Cross-platform, input-transparent top-right overlay toggled with `Ctrl+Alt+S` across Linux X11, Windows Win32, and macOS AppKit via `fullscreen_bar::OverlaySurface`.
- **Frame link** (`framelink`): The per-frame QUIC stream transport for desktop video (including its pure `ReorderBuffer`), pointer shapes, gamepad rumble, and viewer feedback datagrams.

## Peer transport and wire framing

- **Peer transport** (`peer`): The shared client-side connection module (`PeerConn`, `open_route`, `open_target_route`, `open_routes_multi`, `open_control_stream`, `call_tailscale`) that owns `auto`/`lan`/`tailscale` route fallback, traffic profile sizing, link labeling, and one-shot Tailscale RPC.
- **Paired wire codecs** (`proto`): Matched encode/decode helpers (`write_session_hello` / `read_hello`, `write_accepted_reply` / `read_accepted_reply`, `write_files_reply` / `read_files_reply`, `write_folders_reply` / `read_folders_reply`, `write_upload_header` / `read_upload_header`, `write_resume_reply` / `read_resume_reply`, `write_sync_op` / `read_sync_op`, `write_probe_hello` / `write_probe_reply` / `read_probe_reply`) that keep `proto::VERSION = 2` trailing extension slot orders aligned between sender and receiver.

## Subprocess IPC

- **Child event** (`events::ChildEvent`): Typed JSONL record emitted on child `stderr` with the `@cl-event ` prefix when `COMPUTER_LINK_EVENTS=1` is set. Drives launcher session, transfer, sync, and foreground host status (`gui::apply_event`) as well as MCP detached session startup (`mcp::start_session`) without scraping human log prose.

## Agents

- **Job** (`jobs::Job`): A command started on another computer that outlasts the connection that started it. Recorded on the computer that started it. Unrelated to `sync::Job`, the settings of one sync.
- **Capabilities** (`proto::HostCapabilities`): What a computer can do (cores, battery, GPUs, NVENC, free disk), for choosing where to run work.
- **Agent policy** (`mcp::policy::Policy`): The user's limits on what the MCP tools may do on one computer.

## Displays

- **Display topology** (`display_topology::engine::Engine`): The rules of Choose Monitor, which are the same on every platform: a change counts down and goes back unless kept, a preset counts down before it applies, and only one happens at a time.
- **Desktop** (`display_topology::engine::Desktop`): The seam under display topology. Reads, changes and restores one platform's layout.
- **Output** (`randr::Output`): A video connector on a Linux computer, with or without a monitor.

## Power

- **Power budget** (`budget::Machine`): What this computer should do less of, decided from its power source, cores and screen. An update somebody asks for is never held back.

## Folder sync

- **Sync peer seam** (`sync::peer::SyncPeer`): Transport-independent trait implemented by the QUIC `Peer` adapter and in-memory test mocks so `sync::engine::pass` and `sync::engine::verify_push` run deterministically without sockets.

## Launcher UI

- **Background task** (`gui::task::BgTask<T>`): One-shot background job slot (`spawn`, `spawn_blocking`, `spawn_thread`, `poll_state`, `poll`) that wakes egui on completion and replaces ad-hoc `oneshot::channel` boilerplate across launcher modules.

## Host supervision

- **Local host control codec** (`hosting::control`): Shared single-byte opcodes (`OP_STATUS`, `OP_STOP`, `OP_TRANSFERS`), size caps, and JSON encoders/decoders used by Linux Unix sockets, macOS Unix sockets, and Windows named pipes.
