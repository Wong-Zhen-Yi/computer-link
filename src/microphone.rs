//! Opt-in viewer microphone. The host offers one bidirectional stream per
//! activation. Its lifetime controls the device, while Opus uses datagrams
//! so a lost packet never holds up live speech or keyboard input.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use tokio::sync::mpsc;

use crate::{media::Pipe, proto};

#[cfg(any(windows, target_os = "linux", test))]
mod pcm;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(any(windows, test))]
mod usb;

// Five continuation bytes cannot start the u32 in a video feedback report.
pub const TAG: &[u8] = &[0xff; 5];
const OFFER: &[u8; 4] = b"MIC1";
const FRAME_MS: u64 = 20;

fn packet(id: u32, seq: u32, opus: &[u8]) -> Bytes {
    let mut bytes = Vec::with_capacity(TAG.len() + 8 + opus.len());
    bytes.extend_from_slice(TAG);
    bytes.extend_from_slice(&id.to_le_bytes());
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(opus);
    bytes.into()
}

fn unpack(bytes: Bytes, id: u32, last: &mut Option<u32>) -> Option<Bytes> {
    let header = bytes.strip_prefix(TAG)?;
    let stream = u32::from_le_bytes(header.get(..4)?.try_into().ok()?);
    let seq = u32::from_le_bytes(header.get(4..8)?.try_into().ok()?);
    if stream != id || last.is_some_and(|prev| seq <= prev) || !(9..=1283).contains(&header.len()) {
        return None;
    }
    *last = Some(seq);
    Some(bytes.slice(TAG.len() + 8..))
}

fn capture(
    source: &str,
    frames: mpsc::Sender<Bytes>,
    errors: mpsc::Sender<String>,
) -> Result<Pipe> {
    let mut pipe = Pipe::parse(&format!(
        "{source} ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=1 \
         ! opusenc bitrate=32000 frame-size={FRAME_MS} audio-type=voice \
         ! appsink name=sink sync=false max-buffers=2 drop=true"
    ))?;
    let sink = pipe
        .get("sink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("missing microphone appsink"))?;
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let data = sample
                    .buffer()
                    .ok_or(gst::FlowError::Error)?
                    .map_readable()
                    .map_err(|_| gst::FlowError::Error)?;
                let _ = frames.try_send(Bytes::copy_from_slice(&data));
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipe.start("microphone", move |why| {
        let _ = errors.try_send(why);
    })?;
    Ok(pipe)
}

fn default_source() -> &'static str {
    if cfg!(windows) {
        "wasapi2src loopback=false low-latency=true"
    } else if cfg!(target_os = "macos") {
        "osxaudiosrc buffer-time=40000 latency-time=10000"
    } else {
        "pulsesrc name=mic device=@DEFAULT_SOURCE@ buffer-time=40000 latency-time=10000"
    }
}

/// Only called after local consent. The host can refuse or end forwarding
/// but cannot start it. Dropping this future closes the control stream.
pub async fn share(conn: quinn::Connection, live: impl FnOnce()) -> Result<()> {
    share_source(conn, default_source(), live).await
}

async fn share_source(
    conn: quinn::Connection,
    source: &'static str,
    live: impl FnOnce(),
) -> Result<()> {
    let (send, mut recv) = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let mut offer = [0; 4];
        recv.read_exact(&mut offer).await?;
        ensure!(&offer == OFFER, "unexpected microphone stream");
        send.write_all(&[1]).await?;
        anyhow::Ok((send, recv))
    })
    .await
    .context("host did not offer a microphone; update Computer Link on the host")??;
    // Plug and Play may have to enumerate a USB microphone for the first time.
    let ready = tokio::time::timeout(
        Duration::from_secs(35),
        proto::read_msg::<Result<(), String>>(&mut recv),
    )
    .await
    .context("host microphone setup timed out")??
    .context("host closed microphone")?;
    ready.map_err(anyhow::Error::msg)?;
    let id = send.id().index() as u32;
    let (frames, mut rx) = mpsc::channel(3);
    let (errors, mut failed) = mpsc::channel(1);
    let _pipe = tokio::task::spawn_blocking(move || capture(source, frames, errors)).await??;
    let mut first = Some(live);
    let mut seq = 0u32;
    let stopped = proto::read_msg::<String>(&mut recv);
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            Some(why) = failed.recv() => bail!("{why}"),
            why = &mut stopped => bail!("{}", why?.unwrap_or_else(|| "host stopped microphone".into())),
            frame = tokio::time::timeout(Duration::from_secs(5), rx.recv()) => {
                let opus = frame.context("no microphone input; check device permissions")?.context("microphone closed")?;
                if let Some(started) = first.take() {
                    #[cfg(target_os = "linux")]
                    if let Some(mic) = _pipe.pipeline.by_name("mic") {
                        let device = mic.property::<Option<String>>("current-device").unwrap_or_default();
                        ensure!(!device.is_empty() && !device.ends_with(".monitor"), "select a microphone as the default sound input");
                    }
                    started();
                }
                conn.send_datagram(packet(id, seq, &opus))?;
                seq = seq.wrapping_add(1);
            }
        }
    }
}

// GStreamer exposes the Core Audio UID on macOS. On Windows the localized
// speaker label precedes the driver name in parentheses.
#[cfg(any(not(target_os = "linux"), test))]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Endpoint {
    ComputerLink,
    VirtualAudioCable,
    VbCable,
}

#[cfg(any(not(target_os = "linux"), test))]
fn endpoint(name: &str, mac_uid: Option<&str>) -> Option<Endpoint> {
    if let Some(uid) = mac_uid {
        if uid == "com.computer-link.microphone" {
            return Some(Endpoint::ComputerLink);
        }
        return name
            .eq_ignore_ascii_case("VB-Cable")
            .then_some(Endpoint::VbCable);
    }
    let name = name.to_ascii_lowercase();
    if name == "computer link microphone" || name.ends_with(" (computer link microphone)") {
        Some(Endpoint::ComputerLink)
    } else if name == "line 1 (virtual audio cable)" {
        Some(Endpoint::VirtualAudioCable)
    } else if name == "cable input (vb-audio virtual cable)" {
        Some(Endpoint::VbCable)
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn find_device(class: &str) -> Result<Option<(Endpoint, gst::Device)>> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some(class), None);
    monitor.start()?;
    let selected = monitor
        .devices()
        .into_iter()
        .filter_map(|device| {
            #[cfg(target_os = "macos")]
            let uid = Some(device.properties()?.get::<String>("unique-id").ok()?);
            #[cfg(not(target_os = "macos"))]
            let uid = None::<String>;
            let kind = endpoint(&device.display_name(), uid.as_deref())?;
            Some((kind, device))
        })
        .min_by_key(|(kind, _)| *kind);
    monitor.stop();
    Ok(selected)
}

#[cfg(not(target_os = "linux"))]
fn virtual_sink(_errors: mpsc::Sender<String>) -> Result<gst::Element> {
    #[cfg(windows)]
    if let Some(exe) = crate::usbip::client() {
        // An explicit installation opts the host into the USB path. Never
        // route speech to another device after an attachment failure.
        return usb::sink(exe, _errors).map(|(output, _)| output);
    }
    // Never substitute the system speaker. The viewer waits for success
    // here before opening its microphone.
    let (kind, device) = find_device("Audio/Sink")?.context(if cfg!(windows) {
        "install the usbip-win2 client on the Windows host, then click Retry mic"
    } else {
        "install Computer Link Microphone on the Mac using drivers/microphone/macos/setup.sh install, then restart"
    })?;
    log::info!("microphone routed to {}", device.display_name());
    let name = if kind == Endpoint::VbCable {
        "vb_cable"
    } else {
        "mic_sink"
    };
    device.create_element(Some(name)).map_err(Into::into)
}

#[cfg(target_os = "linux")]
fn virtual_sink(errors: mpsc::Sender<String>) -> Result<gst::Element> {
    pipewire::sink(errors)
}

fn playback(sink: gst::Element, errors: mpsc::Sender<String>) -> Result<(Pipe, AppSrc)> {
    let mut pipe = Pipe::parse(
        "appsrc name=src is-live=true format=time do-timestamp=true max-bytes=0 max-buffers=4 leaky-type=downstream \
         caps=audio/x-opus,channel-mapping-family=0,channels=1,rate=48000 \
         ! opusdec ! audioconvert ! audioresample name=out",
    )?;
    sink.set_property("sync", false);
    pipe.pipeline.add(&sink)?;
    pipe.get("out")?.link(&sink)?;
    let src = pipe
        .get("src")?
        .downcast::<AppSrc>()
        .map_err(|_| anyhow!("missing microphone appsrc"))?;
    pipe.start("virtual microphone", move |why| {
        let _ = errors.try_send(why);
    })?;
    Ok((pipe, src))
}

async fn receive(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    packets: &mut mpsc::Receiver<Bytes>,
    mic_return: Option<&gst::Element>,
    sink: impl FnOnce(mpsc::Sender<String>) -> Result<gst::Element> + Send + 'static,
) -> Result<()> {
    send.write_all(OFFER).await?;
    let mut request = [0];
    recv.read_exact(&mut request).await?;
    ensure!(request == [1], "bad microphone request");
    let (errors, mut failed) = mpsc::channel(1);
    let result = tokio::select! {
        _ = recv.read(&mut request) => return Ok(()),
        result = tokio::task::spawn_blocking(move || playback(sink(errors.clone())?, errors)) => result?,
    };
    let (pipe, src) = match result {
        Ok(device) => device,
        Err(e) => {
            proto::write_msg(send, &Err::<(), _>(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    if let Some(gate) = mic_return
        && pipe.pipeline.by_name("vb_cable").is_some()
    {
        gate.set_property("mute", true);
    }
    proto::write_msg(send, &Ok::<_, String>(())).await?;
    let mut last = None;
    loop {
        tokio::select! {
            _ = recv.read(&mut request) => return Ok(()),
            Some(why) = failed.recv() => {
                proto::write_msg(send, &why).await?;
                bail!("{why}");
            }
            Some(bytes) = packets.recv() => {
                if let Some(opus) = unpack(bytes, send.id().index() as u32, &mut last) {
                    let mut buffer = gst::Buffer::from_slice(opus);
                    buffer.make_mut().set_duration(gst::ClockTime::from_mseconds(FRAME_MS));
                    src.push_buffer(buffer)?;
                }
            }
        }
    }
}

pub async fn serve(
    conn: &quinn::Connection,
    mut packets: mpsc::Receiver<Bytes>,
    mic_return: Option<gst::Element>,
) {
    while let Ok((mut send, mut recv)) = conn.open_bi().await {
        if let Err(e) = receive(
            &mut send,
            &mut recv,
            &mut packets,
            mic_return.as_ref(),
            virtual_sink,
        )
        .await
        {
            log::warn!("microphone input stopped: {e:#}");
        }
        if let Some(gate) = &mic_return {
            gate.set_property("mute", false);
        }
        let _ = send.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framelink;
    use tokio::time::timeout;

    #[test]
    fn microphone_prefers_our_device_and_rejects_unrelated_outputs() {
        use Endpoint::*;
        let candidates = [
            "CABLE Input (VB-Audio Virtual Cable)",
            "Line 1 (Virtual Audio Cable)",
            "Lautsprecher (Computer Link Microphone)",
        ];
        let select = |names: &[&str]| names.iter().filter_map(|name| endpoint(name, None)).min();
        assert_eq!(select(&candidates), Some(ComputerLink));
        assert_eq!(select(&candidates[..2]), Some(VirtualAudioCable));
        assert_eq!(select(&candidates[..1]), Some(VbCable));
        assert_eq!(
            select(&["Speakers", "Line 1", "Computer Link Microphone (USB)"]),
            None
        );
        assert_eq!(
            endpoint("Renamed", Some("com.computer-link.microphone")),
            Some(ComputerLink)
        );
        assert_eq!(
            endpoint("Computer Link Microphone", Some("unrelated")),
            None
        );
        assert_eq!(endpoint("VB-Cable", Some("legacy")), Some(VbCable));
    }

    #[test]
    fn microphone_drops_stale_duplicate_empty_and_truncated_packets() {
        let mut last = None;
        for invalid in [
            packet(2, 7, &[1]),
            packet(1, 8, &[]),
            packet(1, 8, &[1]).slice(..10),
        ] {
            assert!(unpack(invalid, 1, &mut last).is_none());
        }
        assert_eq!(
            unpack(packet(1, 3, &[9]), 1, &mut last).unwrap().as_ref(),
            &[9]
        );
        assert!(unpack(packet(1, 3, &[9]), 1, &mut last).is_none());
        assert!(unpack(packet(1, 1, &[9]), 1, &mut last).is_none());
        assert!(unpack(packet(1, 5, &[8]), 1, &mut last).is_some());
    }

    const TONE: &str = "audiotestsrc is-live=true freq=440 samplesperbuffer=960";

    #[tokio::test]
    async fn microphone_round_trip_and_stop_leave_the_desktop_connected() -> Result<()> {
        gst::init()?;
        let (host, viewer, _client) = framelink::tests::connected().await;
        let (tx, mut packets) = mpsc::channel(4);
        let (heard, mut signal) = mpsc::channel(1);
        let mic = async {
            let (mut send, mut recv) = host.open_bi().await?;
            receive(&mut send, &mut recv, &mut packets, None, move |_| {
                let sink = AppSink::builder().build();
                sink.set_callbacks(
                    AppSinkCallbacks::builder()
                        .new_sample(move |s| {
                            let sample = s.pull_sample().unwrap();
                            if sample
                                .buffer()
                                .unwrap()
                                .map_readable()
                                .unwrap()
                                .iter()
                                .any(|&b| b != 0)
                            {
                                let _ = heard.try_send(());
                            }
                            Ok(gst::FlowSuccess::Ok)
                        })
                        .build(),
                );
                Ok(sink.upcast())
            })
            .await
        };
        tokio::pin!(mic);
        let feedback = framelink::read_feedback(&host, &tx);
        tokio::pin!(feedback);
        tokio::select! {
            result = &mut mic => bail!("host ended early: {result:?}"),
            result = &mut feedback => bail!("mic mistaken for feedback: {result:?}"),
            result = share_source(viewer.clone(), TONE, || {}) => bail!("viewer ended early: {result:?}"),
            received = timeout(Duration::from_secs(30), signal.recv()) => received?.context("no decoded audio")?,
        }
        // Dropping the viewer future sends FIN, even without another packet.
        timeout(Duration::from_secs(2), mic).await??;
        assert!(host.close_reason().is_none());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PipeWire on Linux or the installed Computer Link microphone driver"]
    async fn virtual_microphone_delivers_a_test_tone_to_a_recording_app() -> Result<()> {
        gst::init()?;
        let (errors, mut failed) = mpsc::channel(2);
        // Only exercise the project's own device. Never open a default input
        // or send the test tone to a third-party cable.
        #[cfg(target_os = "macos")]
        let (output, input) = {
            let own = |class| -> Result<gst::Element> {
                let (kind, device) = find_device(class)?.context("missing virtual device")?;
                ensure!(
                    kind == Endpoint::ComputerLink,
                    "install Computer Link Microphone"
                );
                Ok(device.create_element(None)?)
            };
            (own("Audio/Sink")?, own("Audio/Source")?)
        };
        #[cfg(target_os = "linux")]
        let (output, input) = (
            virtual_sink(errors.clone())?,
            gst::ElementFactory::make("pulsesrc")
                .property("device", "computer_link_mic")
                .build()?,
        );
        #[cfg(windows)]
        let (output, input) = {
            let errors = errors.clone();
            tokio::task::spawn_blocking(move || {
                let exe = crate::usbip::client().context("install usbip-win2")?;
                let (output, device) = usb::sink(exe, errors)?;
                let input = device.create_element(None)?;
                anyhow::Ok((output, input))
            })
            .await??
        };
        let (frames, mut rx) = mpsc::channel(4);
        let _tone = capture(TONE, frames, errors.clone())?;
        let (_mic, src) = playback(output, errors.clone())?;
        let feed = async {
            while let Some(opus) = rx.recv().await {
                src.push_buffer(gst::Buffer::from_slice(opus))?;
            }
            anyhow::Ok(())
        };
        let listen = async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let mut pipe = Pipe::parse(
                "audioconvert name=convert ! audio/x-raw,format=S16LE ! appsink name=check sync=false",
            )?;
            pipe.pipeline.add(&input)?;
            input.link(&pipe.get("convert")?)?;
            let sink = pipe.get("check")?.downcast::<AppSink>().unwrap();
            let (heard, mut signal) = mpsc::channel(1);
            sink.set_callbacks(
                AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().unwrap();
                        let data = sample.buffer().unwrap().map_readable().unwrap();
                        if data
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .any(|v| i16::from_le_bytes(*v).unsigned_abs() > 1000)
                        {
                            let _ = heard.try_send(());
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            pipe.start("recording app", move |e| {
                let _ = errors.try_send(e);
            })?;
            signal.recv().await.context("no signal")
        };
        tokio::select! {
            result = feed => bail!("tone ended: {result:?}"),
            Some(e) = failed.recv() => bail!("{e}"),
            result = timeout(Duration::from_secs(5),listen) => result?,
        }
    }
}
