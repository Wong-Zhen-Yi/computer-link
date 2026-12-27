//! Capture-only Windows microphone. Computer Link supplies the samples and
//! descriptors. usbip-win2 and Windows' USB Audio 2 driver handle enumeration.
use crate::usbip::{self as wire, UsbDevice};

#[cfg(test)]
use super::pcm::SAMPLES;
use super::pcm::{Pcm, pcm_sink};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use gstreamer as gst;

const NAME: &str = "Computer Link Microphone";
// A single fixed 48 kHz USB Audio Class 2.0 microphone. Each high-speed
// microframe holds six mono samples, 24 valid bits in each 32-bit slot.
const CONFIG: &[u8] = &[
    9, 2, 127, 0, 2, 1, 0, 0x80, 50, 8, 11, 0, 2, 1, 0, 0x20, 2, // interface association
    9, 4, 0, 0, 0, 1, 1, 0x20, 0, // audio control
    9, 0x24, 1, 0, 2, 3, 46, 0, 0, 8, 0x24, 10, 1, 1, 5, 0,
    0, // fixed clock, read-only frequency and validity
    17, 0x24, 2, 4, 1, 2, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 2, // microphone terminal
    12, 0x24, 3, 5, 1, 1, 0, 4, 1, 0, 0, 0, // streaming terminal
    9, 4, 1, 0, 0, 1, 2, 0x20, 0, // zero-bandwidth alternate
    9, 4, 1, 1, 1, 1, 2, 0x20, 0, 16, 0x24, 1, 5, 0, 1, 1, 0, 0, 0, 1, 0, 0, 0, 0,
    0, // mono PCM
    6, 0x24, 2, 1, 4, 24, 7, 5, 0x82, 0x0d, 24, 0, 1, // synchronous isochronous IN
    8, 0x25, 1, 0, 0, 0, 0, 0,
];

impl UsbDevice for Arc<Pcm> {
    fn descriptor(&self) -> [u8; 18] {
        [18, 1, 0, 2, 0xef, 2, 1, 64, 9, 0x12, 1, 0, 0, 1, 1, 2, 3, 1]
    }
    fn configuration(&self) -> &'static [u8] {
        CONFIG
    }
    fn product(&self) -> &'static str {
        NAME
    }
    fn serial(&self) -> String {
        "ComputerLinkMic01".into()
    }
    fn class_control(&self, setup: wire::Setup, data: &[u8]) -> Option<Vec<u8>> {
        if setup.index != 0x100 {
            return None;
        }
        let hz = 48000u32.to_le_bytes();
        match (setup.kind, setup.request, setup.value) {
            (0xa1, 1, 0x100) => Some(hz.to_vec()),
            (0xa1, 2, 0x100) => Some([&[1, 0][..], &hz, &hz, &[0; 4]].concat()),
            (0xa1, 1, 0x200) => Some(vec![1]),
            (0x21, 1, 0x100) if data == hz => Some(vec![]),
            _ => None,
        }
    }
    fn input(&self, packets: usize) -> Vec<u8> {
        let mut samples = vec![0; packets * 6];
        self.capture(&mut samples);
        samples.into_iter().flat_map(i32::to_le_bytes).collect()
    }
}

#[cfg(windows)]
pub(super) fn sink(
    exe: std::path::PathBuf,
    errors: tokio::sync::mpsc::Sender<String>,
) -> Result<(gst::Element, gst::Device)> {
    let pcm = Arc::new(Pcm::default());
    let (lifetime, stopped) = tokio::sync::oneshot::channel::<()>();
    let runtime = tokio::runtime::Handle::current();
    let session = runtime.block_on(wire::attach(exe, pcm.clone()))?;
    let disconnected = errors.clone();
    runtime.spawn(async move {
        if let Err(e) = session.run(stopped).await {
            let _ = disconnected.try_send(format!("USB microphone disconnected: {e}"));
        }
    });
    let started = Instant::now();
    loop {
        anyhow::ensure!(!errors.is_closed(), "microphone setup cancelled");
        if let Some((super::Endpoint::ComputerLink, device)) = super::find_device("Audio/Source")? {
            return Ok((pcm_sink(pcm, lifetime), device));
        }
        if started.elapsed() > Duration::from_secs(20) {
            anyhow::bail!(
                "Windows did not expose Computer Link Microphone. Check the usbip-win2 client and retry"
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::microphone::{capture, playback};
    use bytes::BufMut;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    #[test]
    fn microphone_configuration_and_clock_match_the_capture_format() {
        let mic = Arc::new(Pcm::default());
        assert_eq!(CONFIG[2] as usize, CONFIG.len());
        let mut desc = CONFIG;
        while !desc.is_empty() {
            assert!(desc[0] >= 2);
            desc = &desc[desc[0] as usize..];
        }
        let request = wire::Setup {
            kind: 0xa1,
            request: 1,
            index: 0x100,
            value: 0x100,
        };
        assert_eq!(
            mic.class_control(request, &[]).unwrap(),
            48000u32.to_le_bytes()
        );
    }
    #[test]
    fn recorded_samples_keep_their_sign_and_drop_old_audio() {
        let pcm = Pcm::default();
        pcm.push(&vec![42; 2 * (SAMPLES + 1)]);
        pcm.push(&[0, 128, 255, 127]);
        let mut out = vec![0; SAMPLES + 1];
        pcm.capture(&mut out);
        assert_eq!(&out[SAMPLES - 2..], &[i32::MIN, 0x7fff0000, 0]);
        pcm.push(&[42, 42]);
        pcm.0.lock().unwrap().1 = Some(Instant::now() - Duration::from_secs(1));
        pcm.capture(&mut out);
        assert!(out.iter().all(|&v| v == 0));
    }

    fn import_request() -> [u8; 40] {
        let mut req = [0; 40];
        req[..11].copy_from_slice(&[1, 17, 128, 3, 0, 0, 0, 0, b'1', b'-', b'2']);
        req
    }

    #[tokio::test]
    async fn usb_import_rejects_another_activations_bus_id() -> Result<()> {
        let mic = Arc::new(Pcm::default());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        client.write_all(&import_request()).await?;
        assert!(wire::import(listener, "1-3", &mic).await.is_err());
        Ok(())
    }

    fn capture_request(seq: u32, packets: u32) -> Vec<u8> {
        let mut request = vec![];
        for field in [1, seq, 65537, 1, 2, 0, packets * 24, 0, packets, 1, 0, 0] {
            request.put_u32(field);
        }
        for i in 0..packets {
            request.put_u32(i * 24);
            request.put_u32(24);
            request.put_u64(0);
        }
        request
    }

    #[tokio::test]
    async fn usb_microphone_enumerates_records_decoded_opus_and_disconnects() -> Result<()> {
        gst::init()?;
        let pcm = Arc::new(Pcm::default());
        let mic = pcm.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut client = TcpStream::connect(addr).await?;
        client.set_nodelay(true)?;
        client.write_all(&import_request()).await?;
        let socket = wire::import(listener, "1-2", &mic).await?;
        let mut info = [0; 320];
        client.read_exact(&mut info).await?;
        assert_eq!(&info[..8], &[1, 17, 0, 3, 0, 0, 0, 0]);
        assert_eq!(&info[264..267], b"1-2");
        assert_eq!(info[319], 2);
        assert!(TcpStream::connect(addr).await.is_err());

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (errors, mut failed) = tokio::sync::mpsc::channel(2);
        let (frames, mut rx) = tokio::sync::mpsc::channel(4);
        let _tone = capture(
            "audiotestsrc is-live=true freq=440 samplesperbuffer=960",
            frames,
            errors.clone(),
        )?;
        let (pipe, src) = playback(pcm_sink(pcm, stop), errors)?;
        let probe = async {
            let mut get_descriptor = [0; 48];
            get_descriptor[3] = 1;
            get_descriptor[7] = 1;
            get_descriptor[15] = 1;
            get_descriptor[27] = 18;
            get_descriptor[40..].copy_from_slice(&[128, 6, 0, 1, 0, 0, 18, 0]);
            client.write_all(&get_descriptor).await?;
            let mut desc = [0; 66];
            client.read_exact(&mut desc).await?;
            assert_eq!(&desc[48..52], &[18, 1, 0, 2]);

            let mut cancel = capture_request(2, 1024);
            for field in [2u32, 3, 65537, 1, 2, 2, 0, 0, 0, 0, 0, 0] {
                cancel.put_u32(field);
            }
            client.write_all(&cancel).await?;
            let mut ack = [0; 48];
            client.read_exact(&mut ack).await?;
            assert_eq!(ack[3], 4);
            assert_eq!(&ack[20..24], &(-104i32).to_be_bytes());

            for seq in 4..32 {
                let opus = rx.recv().await.unwrap();
                src.push_buffer(gst::Buffer::from_slice(opus))?;
                client.write_all(&capture_request(seq, 80)).await?;
                let mut audio = [0; 48 + 80 * (24 + 16)];
                client.read_exact(&mut audio).await?;
                assert_eq!(&audio[4..8], &seq.to_be_bytes());
                assert_eq!(&audio[24..28], &1920u32.to_be_bytes());
                assert_eq!(&audio[48 + 1920 + 8..48 + 1920 + 12], &24u32.to_be_bytes());
                if audio[48..48 + 1920]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| i32::from_le_bytes(*p).unsigned_abs() > 1 << 24)
                {
                    drop(src);
                    drop(pipe);
                    assert!(stopped.await.is_err());
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("no test tone on USB capture")
        };
        tokio::select! {
            outcome = wire::serve(socket, mic) => anyhow::bail!("USB server ended early: {outcome:?}"),
            Some(e) = failed.recv() => anyhow::bail!("{e}"),
            outcome = timeout(Duration::from_secs(30), probe) => outcome?,
        }
    }
}
