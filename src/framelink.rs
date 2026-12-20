//! Desktop video on the wire: every frame on its own QUIC stream, so the host
//! can cancel a frame that is no longer worth sending, plus the pointer-shape
//! stream and the viewer's feedback datagrams.
//!
//! Every stream the host opens starts with one byte saying what it carries.
//! A video stream then holds the frame's id (the encoder's sequence number,
//! eight bytes little-endian) and one `VideoFrame`. Streams are opened in
//! frame order, so the viewer reads them in the order it accepts them; a
//! stream the host reset is skipped.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::pacer::Feedback;
use crate::profile::ReorderPolicy;
use crate::proto::VideoFrame;
use crate::telemetry::host::HostTiming;
use crate::telemetry::viewer::{ReorderOutcome, ViewerTelemetry};

const VIDEO: u8 = 0;
const POINTER: u8 = 1;
const GAMEPAD_RUMBLE: u8 = 2;
/// Pointer shapes and controller rumble are small and go ahead of video.
const POINTER_PRIORITY: i32 = 1;

/// Sends frames for the host, each on its own stream.
pub struct Sender {
    frames: mpsc::UnboundedSender<(u64, VideoFrame, Instant, oneshot::Receiver<()>)>,
    cancels: HashMap<u64, oneshot::Sender<()>>,
    delivered: mpsc::UnboundedReceiver<u64>,
}

impl Sender {
    pub fn new(conn: quinn::Connection, timings: bool, telemetry: Option<Arc<HostTiming>>) -> Self {
        let (frames, mut queued) =
            mpsc::unbounded_channel::<(u64, VideoFrame, Instant, oneshot::Receiver<()>)>();
        let (delivered_tx, delivered) = mpsc::unbounded_channel();
        // One task opens each stream and hands its frame to Quinn before the
        // next, so Quinn queues the frames in order; waiting for the viewer's
        // acknowledgement happens on the side.
        tokio::spawn(async move {
            while let Some((id, mut frame, queued_at, mut cancel)) = queued.recv().await {
                if cancel.try_recv().is_ok() {
                    if let Some(t) = &telemetry {
                        t.record_cancelled();
                    }
                    continue;
                }
                let sender_wait = queued_at.elapsed();
                if let Some(t) = &telemetry {
                    t.finalize_queue_wait(frame.host.as_mut(), sender_wait);
                } else if let Some(h) = &mut frame.host {
                    h.queue_us = h
                        .queue_us
                        .saturating_add(crate::telemetry::micros(sender_wait));
                }
                let send_started = Instant::now();
                let out = tokio::select! {
                    biased;
                    _ = cancelled(&mut cancel) => {
                        if let Some(t) = &telemetry {
                            t.record_cancelled();
                        }
                        continue;
                    }
                    opened = conn.open_uni() => match opened {
                        Ok(out) => out,
                        Err(_) => return,
                    },
                };
                match write_frame(out, id, frame, timings, &mut cancel).await {
                    WriteOutcome::Sent(out) => {
                        if let Some(t) = &telemetry {
                            t.record_quic_send(send_started.elapsed());
                        }
                        tokio::spawn(acknowledged(
                            out,
                            id,
                            cancel,
                            delivered_tx.clone(),
                            telemetry.clone(),
                        ));
                    }
                    WriteOutcome::Cancelled => {
                        if let Some(t) = &telemetry {
                            t.record_cancelled();
                        }
                    }
                    WriteOutcome::Failed => {}
                }
            }
        });
        Self {
            frames,
            cancels: HashMap::new(),
            delivered,
        }
    }

    /// Queues frame `id` on a new stream.
    pub fn send(&mut self, id: u64, frame: VideoFrame) {
        if self.cancels.len() > 64 {
            self.cancels.retain(|_, cancel| !cancel.is_closed());
        }
        let (cancel, cancelled) = oneshot::channel();
        self.cancels.insert(id, cancel);
        let _ = self.frames.send((id, frame, Instant::now(), cancelled));
    }

    /// Cancels frame `id`: whatever of it hasn't been sent never will be.
    pub fn reset(&mut self, id: u64) {
        if let Some(cancel) = self.cancels.remove(&id) {
            let _ = cancel.send(());
        }
    }

    /// The next frame the viewer acknowledged in full.
    pub async fn delivered(&mut self) -> u64 {
        match self.delivered.recv().await {
            Some(id) => {
                self.cancels.remove(&id);
                id
            }
            None => std::future::pending().await,
        }
    }
}

/// Resolves once the frame is cancelled, never if its `Sender` just went away.
async fn cancelled(cancel: &mut oneshot::Receiver<()>) {
    if cancel.await.is_err() {
        std::future::pending::<()>().await;
    }
}

enum WriteOutcome {
    Sent(quinn::SendStream),
    Cancelled,
    Failed,
}

/// Writes the frame and finishes its stream.
async fn write_frame(
    mut out: quinn::SendStream,
    id: u64,
    frame: VideoFrame,
    timings: bool,
    cancel: &mut oneshot::Receiver<()>,
) -> WriteOutcome {
    let mut head = [0u8; 9];
    head[0] = VIDEO;
    head[1..].copy_from_slice(&id.to_le_bytes());
    let write = async {
        frame.write_prefixed(&head, timings, &mut out).await?;
        out.finish()?;
        anyhow::Ok(())
    };
    let written = tokio::select! {
        biased;
        _ = cancelled(cancel) => None,
        result = write => Some(result),
    };
    match written {
        None => {
            let _ = out.reset(0u32.into());
            WriteOutcome::Cancelled
        }
        Some(Err(e)) => {
            log::debug!("video frame {id} not sent: {e:#}");
            WriteOutcome::Failed
        }
        Some(Ok(())) => WriteOutcome::Sent(out),
    }
}

/// Reports frame `id` once the viewer acknowledged all of it, unless it is
/// cancelled first.
async fn acknowledged(
    mut out: quinn::SendStream,
    id: u64,
    mut cancel: oneshot::Receiver<()>,
    delivered: mpsc::UnboundedSender<u64>,
    telemetry: Option<Arc<HostTiming>>,
) {
    let stopped = tokio::select! {
        biased;
        _ = cancelled(&mut cancel) => None,
        stopped = out.stopped() => Some(stopped),
    };
    match stopped {
        None => {
            let _ = out.reset(0u32.into());
            if let Some(t) = telemetry {
                t.record_cancelled();
            }
        }
        Some(Ok(None)) => {
            let _ = delivered.send(id);
        }
        Some(_) => {}
    }
}

/// Opens the host's pointer-shape stream.
pub async fn open_pointer(conn: &quinn::Connection) -> Result<quinn::SendStream> {
    let mut out = conn.open_uni().await?;
    out.set_priority(POINTER_PRIORITY)?;
    out.write_all(&[POINTER]).await?;
    Ok(out)
}

/// Opens the host's game controller rumble stream.
pub async fn open_gamepad_rumble(conn: &quinn::Connection) -> Result<quinn::SendStream> {
    let mut out = conn.open_uni().await?;
    out.set_priority(POINTER_PRIORITY)?;
    out.write_all(&[GAMEPAD_RUMBLE]).await?;
    Ok(out)
}

enum StreamEvent {
    Frame(u64, VideoFrame),
    Cancelled(u64),
}

/// Pure in-process frame reorder buffer decoupled from QUIC I/O so reorder
/// timing, grace windows, and skip accounting can be tested directly.
struct ReorderBuffer {
    reorder: ReorderPolicy,
    ready: BTreeMap<u64, (VideoFrame, tokio::time::Instant)>,
    cancelled: HashSet<u64>,
    last_yielded: Option<u64>,
    reorder_deadline: Option<tokio::time::Instant>,
}

impl ReorderBuffer {
    fn new(reorder: ReorderPolicy) -> Self {
        Self {
            reorder,
            ready: BTreeMap::new(),
            cancelled: HashSet::new(),
            last_yielded: None,
            reorder_deadline: None,
        }
    }

    fn prune_stale(&mut self) {
        if let Some(last) = self.last_yielded {
            self.ready.retain(|&id, _| id > last);
            self.cancelled.retain(|&id| id > last);
        }
    }

    fn apply(&mut self, event: StreamEvent, now: tokio::time::Instant) {
        match event {
            StreamEvent::Frame(id, frame) => {
                if self.last_yielded.is_none_or(|last| id > last) {
                    self.ready.insert(id, (frame, now));
                }
            }
            StreamEvent::Cancelled(id) => {
                if self.last_yielded.is_none_or(|last| id > last) {
                    self.cancelled.insert(id);
                }
            }
        }
    }

    #[cfg(test)]
    fn take_ready(
        &mut self,
        now: tokio::time::Instant,
        rtt: Duration,
    ) -> Option<(u64, VideoFrame, ReorderOutcome)> {
        self.take_ready_lazy(now, || (rtt, rtt))
    }

    #[cfg(test)]
    fn take_ready_for_path(
        &mut self,
        now: tokio::time::Instant,
        rtt: Duration,
        min_rtt: Duration,
    ) -> Option<(u64, VideoFrame, ReorderOutcome)> {
        self.take_ready_lazy(now, || (rtt, min_rtt))
    }

    /// Returns the next frame ready to hand to the viewer without blocking, or
    /// `None` if we should wait for more stream events (optionally until
    /// `self.reorder_deadline`). `path` is queried lazily only when a reorder
    /// gap needs RTT-based limits, avoiding a Quinn stats lock on in-order frames.
    fn take_ready_lazy(
        &mut self,
        now: tokio::time::Instant,
        path: impl FnOnce() -> (Duration, Duration),
    ) -> Option<(u64, VideoFrame, ReorderOutcome)> {
        self.prune_stale();
        if self.ready.is_empty() {
            self.reorder_deadline = None;
            return None;
        }
        let Some(last) = self.last_yielded else {
            // At session start, a smaller delta frame can finish reading before
            // the initial keyframe. Prefer a keyframe immediately, and otherwise
            // wait briefly so we don't yield a delta first and drop the keyframe.
            if let Some(key_id) = self
                .ready
                .iter()
                .find_map(|(&id, (frame, _))| frame.keyframe.then_some(id))
            {
                let (frame, arrived_at) = self.ready.remove(&key_id)?;
                self.last_yielded = Some(key_id);
                self.prune_stale();
                self.reorder_deadline = None;
                return Some((
                    key_id,
                    frame,
                    ReorderOutcome {
                        wait: now.saturating_duration_since(arrived_at),
                        ..ReorderOutcome::default()
                    },
                ));
            }
            let (rtt, min_rtt) = path();
            let (grace, max_ahead) = self.reorder.limits_for_path(rtt, min_rtt);
            let give_up = self.ready.len() > max_ahead
                || self
                    .reorder_deadline
                    .is_some_and(|deadline| now >= deadline);
            if give_up {
                let (&id, _) = self.ready.first_key_value()?;
                let (frame, arrived_at) = self.ready.remove(&id)?;
                self.last_yielded = Some(id);
                self.reorder_deadline = None;
                return Some((
                    id,
                    frame,
                    ReorderOutcome {
                        wait: now.saturating_duration_since(arrived_at),
                        timeout_skips: 1,
                        ..ReorderOutcome::default()
                    },
                ));
            }
            self.reorder_deadline.get_or_insert(now + grace);
            return None;
        };
        let expected = last + 1;
        if let Some((frame, arrived_at)) = self.ready.remove(&expected) {
            self.last_yielded = Some(expected);
            self.reorder_deadline = None;
            return Some((
                expected,
                frame,
                ReorderOutcome {
                    wait: now.saturating_duration_since(arrived_at),
                    ..ReorderOutcome::default()
                },
            ));
        }
        // If an older delta frame is missing or stalled and a recovery keyframe
        // has already arrived, jump straight to the newest keyframe.
        if let Some(key_id) = self
            .ready
            .iter()
            .rev()
            .find_map(|(&id, (frame, _))| frame.keyframe.then_some(id))
        {
            let cancelled = u64::from(self.cancelled.contains(&expected));
            let (frame, arrived_at) = self.ready.remove(&key_id)?;
            self.last_yielded = Some(key_id);
            self.prune_stale();
            self.reorder_deadline = None;
            return Some((
                key_id,
                frame,
                ReorderOutcome {
                    wait: now.saturating_duration_since(arrived_at),
                    cancelled_skips: cancelled,
                    timeout_skips: 0,
                    keyframe_jumps: 1,
                },
            ));
        }
        let cancelled = self.cancelled.contains(&expected);
        let (rtt, min_rtt) = path();
        let (grace, max_ahead) = self.reorder.limits_for_path(rtt, min_rtt);
        let timed_out = self.ready.len() > max_ahead
            || self
                .reorder_deadline
                .is_some_and(|deadline| now >= deadline);
        if cancelled || timed_out {
            let (&id, _) = self.ready.first_key_value()?;
            let (frame, arrived_at) = self.ready.remove(&id)?;
            self.last_yielded = Some(id);
            self.prune_stale();
            self.reorder_deadline = None;
            return Some((
                id,
                frame,
                ReorderOutcome {
                    wait: now.saturating_duration_since(arrived_at),
                    cancelled_skips: u64::from(cancelled),
                    timeout_skips: u64::from(!cancelled && timed_out),
                    keyframe_jumps: 0,
                },
            ));
        }
        self.reorder_deadline.get_or_insert(now + grace);
        None
    }

    fn drain_first(
        &mut self,
        now: tokio::time::Instant,
    ) -> Option<(u64, VideoFrame, ReorderOutcome)> {
        self.prune_stale();
        let (&id, _) = self.ready.first_key_value()?;
        let (frame, arrived_at) = self.ready.remove(&id)?;
        self.last_yielded = Some(id);
        Some((
            id,
            frame,
            ReorderOutcome {
                wait: now.saturating_duration_since(arrived_at),
                ..ReorderOutcome::default()
            },
        ))
    }
}

/// The viewer's video frames, reordered by frame id when streams arrive slightly
/// out of order, skipping cancelled frames and jumping straight to keyframes
/// when an older delta frame is missing.
pub struct Frames {
    conn: quinn::Connection,
    events: mpsc::Receiver<StreamEvent>,
    buffer: ReorderBuffer,
    telemetry: Option<Arc<ViewerTelemetry>>,
}

impl Frames {
    /// The next frame, its id, and how long it waited in the local reorder
    /// buffer after arriving over QUIC. Frames the host cancelled are skipped.
    /// `None` once the host stops sending.
    pub async fn next(&mut self) -> Result<Option<(u64, VideoFrame, Duration)>> {
        loop {
            let now = tokio::time::Instant::now();
            while let Ok(event) = self.events.try_recv() {
                self.buffer.apply(event, now);
            }
            if let Some((id, frame, outcome)) = self.buffer.take_ready_lazy(now, || {
                let path = self.conn.stats().path;
                (path.rtt, path.min_rtt)
            }) {
                if let Some(telemetry) = &self.telemetry {
                    telemetry.record_reorder(outcome);
                }
                return Ok(Some((id, frame, outcome.wait)));
            }
            let event = match self.buffer.reorder_deadline {
                Some(deadline) => tokio::select! {
                    event = self.events.recv() => event,
                    _ = tokio::time::sleep_until(deadline) => continue,
                },
                None => self.events.recv().await,
            };
            match event {
                Some(event) => self.buffer.apply(event, tokio::time::Instant::now()),
                None => {
                    if let Some((id, frame, outcome)) =
                        self.buffer.drain_first(tokio::time::Instant::now())
                    {
                        if let Some(telemetry) = &self.telemetry {
                            telemetry.record_reorder(outcome);
                        }
                        return Ok(Some((id, frame, outcome.wait)));
                    }
                    return match self.conn.close_reason() {
                        Some(reason) => Err(anyhow!(reason)),
                        None => Ok(None),
                    };
                }
            }
        }
    }
}

/// Sorts the host's streams for the viewer: video frames, read concurrently so
/// a stalled stream cannot block pointer shapes, rumble or a recovery keyframe,
/// plus the pointer-shape and gamepad-rumble streams if the host opens them.
pub fn accept(
    conn: quinn::Connection,
    timings: bool,
    reorder: ReorderPolicy,
    telemetry: Option<Arc<ViewerTelemetry>>,
) -> (
    Frames,
    oneshot::Receiver<quinn::RecvStream>,
    oneshot::Receiver<quinn::RecvStream>,
) {
    let (events_tx, events) = mpsc::channel(256);
    let (pointer, pointer_rx) = oneshot::channel();
    let pointer = Arc::new(Mutex::new(Some(pointer)));
    let (rumble, rumble_rx) = oneshot::channel();
    let rumble = Arc::new(Mutex::new(Some(rumble)));
    tokio::spawn({
        let conn = conn.clone();
        async move {
            loop {
                let mut recv = tokio::select! {
                    _ = events_tx.closed() => return,
                    accepted = conn.accept_uni() => match accepted {
                        Ok(recv) => recv,
                        Err(_) => return,
                    },
                };
                let events_tx = events_tx.clone();
                let pointer = pointer.clone();
                let rumble = rumble.clone();
                tokio::spawn(async move {
                    let mut kind = [0u8];
                    if recv.read_exact(&mut kind).await.is_err() {
                        // Cancelled before anything was sent.
                        return;
                    }
                    match kind[0] {
                        VIDEO => {
                            let mut id = [0u8; 8];
                            if recv.read_exact(&mut id).await.is_err() {
                                return;
                            }
                            let id = u64::from_le_bytes(id);
                            let event = match VideoFrame::read(&mut recv, timings).await {
                                Ok(Some(frame)) => StreamEvent::Frame(id, frame),
                                Ok(None) => StreamEvent::Cancelled(id),
                                Err(e) => {
                                    log::trace!("skipped a cancelled video frame {id}: {e:#}");
                                    StreamEvent::Cancelled(id)
                                }
                            };
                            let _ = events_tx.send(event).await;
                        }
                        POINTER => {
                            if let Some(pointer) = pointer.lock().unwrap().take() {
                                let _ = pointer.send(recv);
                            }
                        }
                        GAMEPAD_RUMBLE => {
                            if let Some(rumble) = rumble.lock().unwrap().take() {
                                let _ = rumble.send(recv);
                            }
                        }
                        other => log::debug!("ignored a stream of unknown kind {other}"),
                    }
                });
            }
        }
    });
    (
        Frames {
            conn,
            events,
            buffer: ReorderBuffer::new(reorder),
            telemetry,
        },
        pointer_rx,
        rumble_rx,
    )
}

/// `Feedback` as it crosses the network.
#[derive(Serialize, Deserialize)]
struct WireFeedback {
    queue_delay_us: u32,
    need_keyframe: bool,
}

/// Sends the viewer's report as a datagram. A lost one is covered by the next.
pub fn send_feedback(conn: &quinn::Connection, feedback: Feedback) {
    let wire = WireFeedback {
        queue_delay_us: feedback.queue_delay.as_micros().min(u32::MAX as u128) as u32,
        need_keyframe: feedback.need_keyframe,
    };
    let mut buf = [0u8; 16];
    if let Ok(bytes) = postcard::to_slice(&wire, &mut buf) {
        let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(bytes));
    }
}

/// The viewer's next report.
pub async fn read_feedback(
    conn: &quinn::Connection,
    mic: &mpsc::Sender<bytes::Bytes>,
) -> Result<Feedback> {
    loop {
        let datagram = conn.read_datagram().await?;
        // Exactly one reader for viewer datagrams. A blocked mic must never delay video.
        if datagram.starts_with(crate::microphone::TAG) {
            let _ = mic.try_send(datagram);
        } else if let Ok(wire) = postcard::from_bytes::<WireFeedback>(&datagram) {
            return Ok(Feedback {
                queue_delay: Duration::from_micros(wire.queue_delay_us as u64),
                need_keyframe: wire.need_keyframe,
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pacer::Feedback;
    use crate::profile::Profile;
    use crate::proto::{Cursor, VideoFrame};
    use std::time::Duration;

    fn frame(timestamp_us: u64, keyframe: bool, len: usize) -> VideoFrame {
        VideoFrame {
            timestamp_us,
            keyframe,
            data: bytes::Bytes::from(vec![timestamp_us as u8; len]),
            host: None,
            transfer: Duration::ZERO,
        }
    }

    /// A host and viewer connected over loopback QUIC.
    pub(crate) async fn connected() -> (quinn::Connection, quinn::Connection, quinn::Endpoint) {
        let (server, _) = crate::net::test_server("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            (conn, server)
        });
        let client = crate::net::client().unwrap();
        let viewer = client
            .connect(addr, crate::net::CERT_NAME)
            .unwrap()
            .await
            .unwrap();
        let (host, server) = accept.await.unwrap();
        drop(server);
        (host, viewer, client)
    }

    #[tokio::test]
    async fn frames_arrive_in_order_and_are_reported_delivered() {
        let (host, viewer, _client) = connected().await;
        let mut sender = Sender::new(host.clone(), false, None);
        for id in 0..5 {
            sender.send(id, frame(id, id == 0, 20_000));
        }
        let (mut frames, _, _) =
            accept(viewer.clone(), false, Profile::Game.reorder_policy(), None);
        for id in 0..5 {
            let (got, frame, _) = frames.next().await.unwrap().unwrap();
            assert_eq!(got, id);
            assert_eq!(frame.timestamp_us, id);
            assert_eq!(frame.keyframe, id == 0);
            assert_eq!(frame.data, vec![id as u8; 20_000]);
        }
        let mut delivered: Vec<u64> = Vec::new();
        while delivered.len() < 5 {
            delivered.push(sender.delivered().await);
        }
        delivered.sort();
        assert_eq!(delivered, [0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn sender_records_quic_send_timings_and_preserves_framing_on_missing_host_timings() {
        let (host, viewer, _client) = connected().await;
        let timing = HostTiming::new();
        let mut sender = Sender::new(host.clone(), true, Some(timing.clone()));
        // Frame 0 has `host: None` (unmatched PTS), frame 1 is cancelled, frame 2 has real timings.
        sender.send(0, frame(0, true, 1200));
        sender.send(1, frame(1, false, 4_000_000));
        sender.reset(1);
        let mut f2 = frame(2, true, 1200);
        f2.host = Some(crate::proto::HostTimings {
            encode_us: 3_500,
            queue_us: 100,
        });
        sender.send(2, f2);

        let (mut frames, _, _) = accept(viewer.clone(), true, Profile::Game.reorder_policy(), None);
        let (id0, got0, _) = frames.next().await.unwrap().unwrap();
        assert_eq!(id0, 0);
        assert_eq!(got0.host, Some(crate::proto::HostTimings::default()));
        assert_eq!(got0.data, vec![0; 1200]);

        let (id2, got2, _) = frames.next().await.unwrap().unwrap();
        assert_eq!(id2, 2);
        assert_eq!(got2.host.unwrap().encode_us, 3_500);
        assert!(got2.host.unwrap().queue_us >= 100);
        assert_eq!(got2.data, vec![2; 1200]);

        // Wait until both sent frames are acknowledged so the sender task has recorded them.
        let mut delivered = Vec::new();
        while delivered.len() < 2 {
            delivered.push(sender.delivered().await);
        }
        let snap = timing.take_snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(snap.drops.cancelled, 1);
        assert!(snap.host_queue.is_some_and(|s| s.count >= 2));
        assert!(snap.quic_send.is_some_and(|s| s.count >= 2));
    }

    #[tokio::test]
    async fn a_cancelled_frame_is_skipped_and_later_frames_still_arrive() {
        let (host, viewer, _client) = connected().await;
        let mut sender = Sender::new(host.clone(), false, None);
        sender.send(0, frame(0, true, 1000));
        sender.send(1, frame(1, false, 4_000_000));
        sender.reset(1);
        sender.send(2, frame(2, true, 1000));
        let (mut frames, _, _) =
            accept(viewer.clone(), false, Profile::Game.reorder_policy(), None);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 0);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 2);
    }

    #[tokio::test]
    async fn pointer_shapes_travel_beside_the_video() {
        let (host, viewer, _client) = connected().await;
        let mut shapes = open_pointer(&host).await.unwrap();
        crate::proto::write_msg(&mut shapes, &Cursor::Show { id: 7 })
            .await
            .unwrap();
        let mut sender = Sender::new(host.clone(), false, None);
        sender.send(0, frame(0, true, 1000));
        let (mut frames, pointer, _) =
            accept(viewer.clone(), false, Profile::Game.reorder_policy(), None);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 0);
        let mut pointer = pointer.await.unwrap();
        let msg = crate::proto::read_msg::<Cursor>(&mut pointer)
            .await
            .unwrap();
        assert!(matches!(msg, Some(Cursor::Show { id: 7 })));
    }

    #[tokio::test]
    async fn gamepad_rumble_travels_beside_the_video() {
        let (host, viewer, _client) = connected().await;
        let mut rumble_out = open_gamepad_rumble(&host).await.unwrap();
        let expected = crate::proto::GamepadRumble {
            id: 1,
            large_motor: 200,
            small_motor: 90,
        };
        crate::proto::write_msg(&mut rumble_out, &expected)
            .await
            .unwrap();
        let mut sender = Sender::new(host.clone(), false, None);
        sender.send(0, frame(0, true, 1000));
        let (mut frames, _, rumble_in) =
            accept(viewer.clone(), false, Profile::Game.reorder_policy(), None);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 0);
        let mut rumble_in = rumble_in.await.unwrap();
        let got = crate::proto::read_msg::<crate::proto::GamepadRumble>(&mut rumble_in)
            .await
            .unwrap();
        assert_eq!(got, Some(expected));
    }

    #[tokio::test]
    async fn viewer_feedback_reaches_the_host() {
        let (host, viewer, _client) = connected().await;
        let sent = Feedback {
            queue_delay: Duration::from_micros(12_345),
            need_keyframe: true,
        };
        let (mic, _rx) = mpsc::channel(1);
        // Even a full microphone queue must not block the feedback reader.
        mic.try_send(bytes::Bytes::new()).unwrap();
        viewer
            .send_datagram(bytes::Bytes::from_static(crate::microphone::TAG))
            .unwrap();
        send_feedback(&viewer, sent);
        let got = tokio::time::timeout(Duration::from_secs(2), read_feedback(&host, &mic))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, sent);
    }

    #[tokio::test]
    async fn reorders_slightly_out_of_order_frames_and_jumps_to_keyframes() {
        let (host, viewer, _client) = connected().await;
        let (events_tx, events) = mpsc::channel(16);
        let telemetry = ViewerTelemetry::new();
        // Use a grace period well above Windows' ~15.6 ms timer tick so the
        // 2 ms delayed frame below reliably arrives within the reorder window.
        let policy = ReorderPolicy {
            min_grace: Duration::from_millis(200),
            max_grace: Duration::from_millis(500),
            ..Profile::Game.reorder_policy()
        };
        let mut frames = Frames {
            conn: viewer,
            events,
            buffer: ReorderBuffer::new(policy),
            telemetry: Some(telemetry.clone()),
        };
        drop(host);
        // Frame 0 arrives first.
        events_tx
            .send(StreamEvent::Frame(0, frame(0, true, 100)))
            .await
            .unwrap();
        assert_eq!(frames.next().await.unwrap().unwrap().0, 0);

        // Frame 2 arrives slightly ahead of Frame 1: `next()` waits briefly and
        // delivers 1 then 2 in order once 1 lands.
        events_tx
            .send(StreamEvent::Frame(2, frame(2, false, 100)))
            .await
            .unwrap();
        let tx = events_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            let _ = tx.send(StreamEvent::Frame(1, frame(1, false, 100))).await;
        });
        assert_eq!(frames.next().await.unwrap().unwrap().0, 1);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 2);

        // Frame 3 is missing, Frame 4 (delta) and Frame 5 (keyframe) arrive:
        // jumps straight to Frame 5 without waiting for Frame 3.
        events_tx
            .send(StreamEvent::Frame(4, frame(4, false, 100)))
            .await
            .unwrap();
        events_tx
            .send(StreamEvent::Frame(5, frame(5, true, 100)))
            .await
            .unwrap();
        assert_eq!(frames.next().await.unwrap().unwrap().0, 5);

        let snap = telemetry.take_snapshot(Duration::from_secs(1), Default::default());
        assert_eq!(
            snap.sample.details.as_deref().unwrap().drops.keyframe_jumps,
            1
        );

        // Startup out-of-order: delta frame 1 finishes before keyframe 0.
        // `Frames::next` waits briefly and delivers keyframe 0 first, then 1.
        let (events_tx2, events2) = mpsc::channel(16);
        let mut startup = Frames {
            conn: frames.conn,
            events: events2,
            buffer: ReorderBuffer::new(policy),
            telemetry: None,
        };
        events_tx2
            .send(StreamEvent::Frame(1, frame(1, false, 100)))
            .await
            .unwrap();
        let tx = events_tx2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            let _ = tx.send(StreamEvent::Frame(0, frame(0, true, 100))).await;
        });
        assert_eq!(startup.next().await.unwrap().unwrap().0, 0);
        assert_eq!(startup.next().await.unwrap().unwrap().0, 1);
    }

    #[test]
    fn reorder_grace_scales_with_rtt_so_single_retransmits_land_in_order() {
        let reorder = Profile::Game.reorder_policy();
        let mut buf = ReorderBuffer::new(reorder);

        let rtt = Duration::from_millis(25);
        let (grace, ahead) = reorder.limits(rtt);
        assert_eq!(grace, Duration::from_millis(35));
        assert!(ahead >= 3);

        let t0 = tokio::time::Instant::now();
        buf.apply(StreamEvent::Frame(0, frame(0, true, 100)), t0);
        assert_eq!(buf.take_ready(t0, rtt).unwrap().0, 0);

        // Frames 2 and 3 arrive while frame 1 is being retransmitted over a 25 ms RTT link.
        buf.apply(StreamEvent::Frame(2, frame(2, false, 100)), t0);
        assert!(buf.take_ready(t0, rtt).is_none());
        buf.apply(StreamEvent::Frame(3, frame(3, false, 100)), t0);
        // After 25 ms (within the 35 ms RTT-scaled grace), we still wait for frame 1.
        assert!(
            buf.take_ready(t0 + Duration::from_millis(25), rtt)
                .is_none()
        );
        // Frame 1 lands at 30 ms: all three deliver in order, recording wait on buffered frames.
        let t1 = t0 + Duration::from_millis(30);
        buf.apply(StreamEvent::Frame(1, frame(1, false, 100)), t1);
        assert_eq!(buf.take_ready(t1, rtt).unwrap().0, 1);
        let (id2, _, out2) = buf.take_ready(t1, rtt).unwrap();
        assert_eq!(id2, 2);
        assert_eq!(out2.wait, Duration::from_millis(30));
        assert_eq!(buf.take_ready(t1, rtt).unwrap().0, 3);

        // Once the scaled grace expires, we give up, yield the newer frame, and count the timeout.
        buf.apply(StreamEvent::Frame(5, frame(5, false, 100)), t1);
        assert!(buf.take_ready(t1, rtt).is_none());
        let (id5, _, out5) = buf.take_ready(t1 + grace, rtt).unwrap();
        assert_eq!(id5, 5);
        assert_eq!(out5.timeout_skips, 1);
        assert_eq!(out5.wait, grace);
    }

    #[test]
    fn work_mode_absorbs_high_rtt_retransmits_while_game_caps_wait() {
        let work = Profile::Work.reorder_policy();
        let game = Profile::Game.reorder_policy();
        let mut buf = ReorderBuffer::new(work);

        let rtt = Duration::from_millis(90);
        let (work_grace, work_ahead) = work.limits(rtt);
        assert_eq!(work_grace, Duration::from_millis(110));
        assert!(work_ahead >= 8);
        // A 250 ms overseas path waits one retransmission (250 + 20 ms) instead
        // of giving up at 150 ms, which is shorter than the round trip.
        assert_eq!(
            work.limits(Duration::from_millis(250)),
            (Duration::from_millis(270), 18)
        );
        assert_eq!(
            work.limits(Duration::from_millis(400)).0,
            Duration::from_millis(420)
        );
        assert_eq!(
            work.limits(Duration::from_millis(800)).0,
            Duration::from_millis(480)
        );
        // Game mode caps reorder wait tighter so gameplay skips to a keyframe instead of freezing.
        assert_eq!(game.limits(rtt).0, Duration::from_millis(60));

        let t0 = tokio::time::Instant::now();
        buf.apply(StreamEvent::Frame(0, frame(0, true, 100)), t0);
        assert_eq!(buf.take_ready(t0, rtt).unwrap().0, 0);

        // Six newer frames arrive over ~95 ms while frame 1 is retransmitted.
        for id in 2..=7 {
            let at = t0 + Duration::from_millis((id - 1) * 15);
            buf.apply(StreamEvent::Frame(id, frame(id, false, 100)), at);
            assert!(buf.take_ready(at, rtt).is_none());
        }
        let t1 = t0 + Duration::from_millis(95);
        buf.apply(StreamEvent::Frame(1, frame(1, false, 100)), t1);
        for id in 1..=7 {
            assert_eq!(buf.take_ready(t1, rtt).unwrap().0, id);
        }
    }

    #[test]
    fn wifi_jitter_widens_reorder_grace_so_wireless_retransmit_lands_in_order() {
        let reorder = Profile::Game.reorder_policy();
        let mut buf = ReorderBuffer::new(reorder);

        let rtt = Duration::from_millis(8);
        let min_rtt = Duration::from_millis(2);
        let t0 = tokio::time::Instant::now();
        buf.apply(StreamEvent::Frame(0, frame(0, true, 100)), t0);
        assert_eq!(buf.take_ready_for_path(t0, rtt, min_rtt).unwrap().0, 0);

        // Frame 2 lands while frame 1 is retransmitted over jittery Wi-Fi (22 ms).
        // Without the jitter cushion (18 ms grace), frame 2 would be yielded early.
        buf.apply(StreamEvent::Frame(2, frame(2, false, 100)), t0);
        assert!(buf.take_ready_for_path(t0, rtt, min_rtt).is_none());
        assert!(
            buf.take_ready_for_path(t0 + Duration::from_millis(20), rtt, min_rtt)
                .is_none()
        );
        let t1 = t0 + Duration::from_millis(22);
        buf.apply(StreamEvent::Frame(1, frame(1, false, 100)), t1);
        assert_eq!(buf.take_ready_for_path(t1, rtt, min_rtt).unwrap().0, 1);
        assert_eq!(buf.take_ready_for_path(t1, rtt, min_rtt).unwrap().0, 2);
    }

    #[tokio::test]
    async fn frames_next_returns_reorder_wait_after_gap_timeout() {
        let (_host, viewer, _client) = connected().await;
        let (tx, rx) = mpsc::channel(16);
        let mut frames = Frames {
            conn: viewer,
            events: rx,
            buffer: ReorderBuffer::new(Profile::Game.reorder_policy()),
            telemetry: None,
        };
        tx.send(StreamEvent::Frame(0, frame(0, true, 100)))
            .await
            .unwrap();
        let (id0, _, wait0) = frames.next().await.unwrap().unwrap();
        assert_eq!(id0, 0);
        assert!(wait0 < Duration::from_millis(5));

        // Frame 1 is missing, so frame 2 waits out the reorder grace window.
        tx.send(StreamEvent::Frame(2, frame(2, false, 100)))
            .await
            .unwrap();
        let (id2, _, wait2) = frames.next().await.unwrap().unwrap();
        assert_eq!(id2, 2);
        assert!(
            wait2 >= Profile::Game.reorder_policy().min_grace,
            "expected reorder wait ({wait2:?}) to reflect the grace hold"
        );
    }
}
