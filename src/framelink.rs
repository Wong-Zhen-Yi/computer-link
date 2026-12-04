//! Desktop video on the wire: every frame on its own QUIC stream, so the host
//! can cancel a frame that is no longer worth sending, plus the pointer-shape
//! stream and the viewer's feedback datagrams.
//!
//! Every stream the host opens starts with one byte saying what it carries.
//! A video stream then holds the frame's id (the encoder's sequence number,
//! eight bytes little-endian) and one `VideoFrame`. Streams are opened in
//! frame order, so the viewer reads them in the order it accepts them; a
//! stream the host reset is skipped.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::pacer::Feedback;
use crate::proto::VideoFrame;

const VIDEO: u8 = 0;
const POINTER: u8 = 1;
/// Pointer shapes are small and go ahead of video.
const POINTER_PRIORITY: i32 = 1;

/// Sends frames for the host, each on its own stream.
pub struct Sender {
    frames: mpsc::UnboundedSender<(u64, VideoFrame, oneshot::Receiver<()>)>,
    cancels: HashMap<u64, oneshot::Sender<()>>,
    delivered: mpsc::UnboundedReceiver<u64>,
}

impl Sender {
    pub fn new(conn: quinn::Connection) -> Self {
        let (frames, mut queued) =
            mpsc::unbounded_channel::<(u64, VideoFrame, oneshot::Receiver<()>)>();
        let (delivered_tx, delivered) = mpsc::unbounded_channel();
        // One task opens each stream and hands its frame to Quinn before the
        // next, so Quinn queues the frames in order; waiting for the viewer's
        // acknowledgement happens on the side.
        tokio::spawn(async move {
            while let Some((id, frame, mut cancel)) = queued.recv().await {
                if cancel.try_recv().is_ok() {
                    continue;
                }
                let Ok(out) = conn.open_uni().await else {
                    return;
                };
                if let Some(out) = write_frame(out, id, frame, &mut cancel).await {
                    tokio::spawn(acknowledged(out, id, cancel, delivered_tx.clone()));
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
        self.cancels.retain(|_, cancel| !cancel.is_closed());
        let (cancel, cancelled) = oneshot::channel();
        self.cancels.insert(id, cancel);
        let _ = self.frames.send((id, frame, cancelled));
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
            Some(id) => id,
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

/// Writes the frame and finishes its stream. Returns the stream to wait on, or
/// `None` if the frame was cancelled or the stream failed.
async fn write_frame(
    mut out: quinn::SendStream,
    id: u64,
    frame: VideoFrame,
    cancel: &mut oneshot::Receiver<()>,
) -> Option<quinn::SendStream> {
    let mut head = [0u8; 9];
    head[0] = VIDEO;
    head[1..].copy_from_slice(&id.to_le_bytes());
    let write = async {
        out.write_all(&head).await?;
        frame.write(&mut out).await?;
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
            None
        }
        Some(Err(e)) => {
            log::debug!("video frame {id} not sent: {e:#}");
            None
        }
        Some(Ok(())) => Some(out),
    }
}

/// Reports frame `id` once the viewer acknowledged all of it, unless it is
/// cancelled first.
async fn acknowledged(
    mut out: quinn::SendStream,
    id: u64,
    mut cancel: oneshot::Receiver<()>,
    delivered: mpsc::UnboundedSender<u64>,
) {
    let stopped = tokio::select! {
        biased;
        _ = cancelled(&mut cancel) => None,
        stopped = out.stopped() => Some(stopped),
    };
    match stopped {
        None => {
            let _ = out.reset(0u32.into());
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

/// The viewer's video frames, in the order the host sent them.
pub struct Frames {
    conn: quinn::Connection,
    streams: mpsc::Receiver<quinn::RecvStream>,
    timings: bool,
}

impl Frames {
    /// The next frame and its id. Frames the host cancelled are skipped.
    /// `None` once the host stops sending.
    pub async fn next(&mut self) -> Result<Option<(u64, VideoFrame)>> {
        loop {
            let Some(mut recv) = self.streams.recv().await else {
                return match self.conn.close_reason() {
                    Some(reason) => Err(anyhow!(reason)),
                    None => Ok(None),
                };
            };
            let read = async {
                let mut id = [0u8; 8];
                recv.read_exact(&mut id).await?;
                let frame = VideoFrame::read(&mut recv, self.timings).await?;
                anyhow::Ok(frame.map(|f| (u64::from_le_bytes(id), f)))
            };
            match read.await {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => {}
                Err(e) => {
                    if let Some(reason) = self.conn.close_reason() {
                        return Err(anyhow!(reason));
                    }
                    log::trace!("skipped a cancelled video frame: {e:#}");
                }
            }
        }
    }
}

/// Sorts the host's streams for the viewer: video frames, in order, and the
/// pointer-shape stream if the host opens one.
pub fn accept(
    conn: quinn::Connection,
    timings: bool,
) -> (Frames, oneshot::Receiver<quinn::RecvStream>) {
    let (video, streams) = mpsc::channel(256);
    let (pointer, pointer_rx) = oneshot::channel();
    tokio::spawn({
        let conn = conn.clone();
        async move {
            let mut pointer = Some(pointer);
            while let Ok(mut recv) = conn.accept_uni().await {
                let mut kind = [0u8];
                if recv.read_exact(&mut kind).await.is_err() {
                    // Cancelled before anything was sent.
                    continue;
                }
                match kind[0] {
                    VIDEO => {
                        if video.send(recv).await.is_err() {
                            return;
                        }
                    }
                    POINTER => {
                        if let Some(pointer) = pointer.take() {
                            let _ = pointer.send(recv);
                        }
                    }
                    other => log::debug!("ignored a stream of unknown kind {other}"),
                }
            }
        }
    });
    (
        Frames {
            conn,
            streams,
            timings,
        },
        pointer_rx,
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
    if let Ok(bytes) = postcard::to_stdvec(&wire) {
        let _ = conn.send_datagram(bytes.into());
    }
}

/// The viewer's next report.
pub async fn read_feedback(conn: &quinn::Connection) -> Result<Feedback> {
    loop {
        let datagram = conn.read_datagram().await?;
        if let Ok(wire) = postcard::from_bytes::<WireFeedback>(&datagram) {
            return Ok(Feedback {
                queue_delay: Duration::from_micros(wire.queue_delay_us as u64),
                need_keyframe: wire.need_keyframe,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacer::Feedback;
    use crate::proto::{Cursor, VideoFrame};
    use std::time::Duration;

    fn frame(timestamp_us: u64, keyframe: bool, len: usize) -> VideoFrame {
        VideoFrame {
            timestamp_us,
            keyframe,
            data: vec![timestamp_us as u8; len],
            host: None,
            transfer: Duration::ZERO,
        }
    }

    /// A host and viewer connected over loopback QUIC.
    async fn connected() -> (quinn::Connection, quinn::Connection, quinn::Endpoint) {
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
        let mut sender = Sender::new(host.clone());
        for id in 0..5 {
            sender.send(id, frame(id, id == 0, 20_000));
        }
        let (mut frames, _) = accept(viewer.clone(), false);
        for id in 0..5 {
            let (got, frame) = frames.next().await.unwrap().unwrap();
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
    async fn a_cancelled_frame_is_skipped_and_later_frames_still_arrive() {
        let (host, viewer, _client) = connected().await;
        let mut sender = Sender::new(host.clone());
        sender.send(0, frame(0, true, 1000));
        sender.send(1, frame(1, false, 4_000_000));
        sender.reset(1);
        sender.send(2, frame(2, true, 1000));
        let (mut frames, _) = accept(viewer.clone(), false);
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
        let mut sender = Sender::new(host.clone());
        sender.send(0, frame(0, true, 1000));
        let (mut frames, pointer) = accept(viewer.clone(), false);
        assert_eq!(frames.next().await.unwrap().unwrap().0, 0);
        let mut pointer = pointer.await.unwrap();
        let msg = crate::proto::read_msg::<Cursor>(&mut pointer)
            .await
            .unwrap();
        assert!(matches!(msg, Some(Cursor::Show { id: 7 })));
    }

    #[tokio::test]
    async fn viewer_feedback_reaches_the_host() {
        let (host, viewer, _client) = connected().await;
        let sent = Feedback {
            queue_delay: Duration::from_micros(12_345),
            need_keyframe: true,
        };
        send_feedback(&viewer, sent);
        let got = tokio::time::timeout(Duration::from_secs(2), read_feedback(&host))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, sent);
    }
}
