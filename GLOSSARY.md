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
