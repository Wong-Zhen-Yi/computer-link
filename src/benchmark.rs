//! Live synthetic frames exercise the codecs without capturing a user's screen.
use crate::{Profile, media};
use anyhow::{Context, Result, bail, ensure};
use gstreamer::{self as gst, prelude::*};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const FRAMES: usize = 180;

pub fn run() -> Result<()> {
    let caps = media::Capabilities::detect()?;
    let mut tried = 0;
    for encoder in &caps.encoders {
        for decoder in &caps.decoders {
            match measure(encoder, decoder) {
                Ok(()) => return Ok(()),
                Err(e) => eprintln!("{encoder} / {decoder}: {e:#}"),
            }
            tried += 1;
            if tried >= 6 {
                bail!("Six codec combinations failed. Check cl config --check");
            }
        }
    }
    bail!("No usable H.264 codec pair. Check cl config --check")
}

fn measure(encoder: &str, decoder: &str) -> Result<()> {
    let format = if encoder == "openh264enc" {
        "I420"
    } else {
        "NV12"
    };
    let enc_caps = media::encoder_output_caps(encoder);
    let download = if decoder == "vulkanh264dec" {
        " ! vulkandownload"
    } else {
        ""
    };
    // Request system-memory `video/x-raw` before `appsink` so macOS `vtdec_hw`
    // does not negotiate `memory:GLMemory` without an NSApplication runloop.
    let pipe = media::Pipe::parse(&format!(
        "videotestsrc is-live=true pattern=ball num-buffers={FRAMES} \
         ! video/x-raw,width=1920,height=1080,framerate=60/1,format={format} \
         ! {encoder} name=enc{enc_caps} ! h264parse ! {decoder}{download} ! video/x-raw \
         ! appsink name=sink sync=false max-buffers=4"
    ))?;
    let enc = pipe.get("enc")?;
    media::configure_encoder(
        &enc,
        encoder,
        media::EncoderSettings::from_policy(
            Profile::Work.encoder_policy(crate::profile::PathHint::new(false, Duration::ZERO)),
        ),
    );
    let times = Arc::new(Mutex::new(Vec::with_capacity(FRAMES)));
    let capture = times.clone();
    enc.static_pad("sink")
        .context("missing encoder input")?
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            capture.lock().unwrap().push(Instant::now());
            gst::PadProbeReturn::Ok
        })
        .context("Could not time input")?;
    let sink = pipe
        .get("sink")?
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    let start = Instant::now();
    pipe.pipeline.set_state(gst::State::Playing)?;
    let mut output = Vec::new();
    while start.elapsed() < Duration::from_secs(10) && output.len() < FRAMES {
        if sink
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .is_none()
        {
            break;
        }
        output.push(Instant::now());
    }
    let times = times.lock().unwrap();
    ensure!(
        output.len() == FRAMES && times.len() == FRAMES,
        "Decoded {} of {FRAMES} frames",
        output.len()
    );
    let mut latencies: Vec<_> = output
        .iter()
        .zip(times.iter())
        .map(|(end, begin)| end.duration_since(*begin))
        .collect();
    latencies.sort();
    let fps = (FRAMES - 1) as f64
        / output
            .last()
            .unwrap()
            .duration_since(output[0])
            .as_secs_f64();
    println!(
        "1080p60 synthetic motion   {encoder} → {decoder}\n{FRAMES}/{FRAMES} frames   {fps:.1} fps   first frame {:.1} ms\nCodec round trip   median {:.1} ms   p95 {:.1} ms\nExcludes screen capture, network and display.",
        output[0].duration_since(start).as_secs_f64() * 1000.,
        latencies[FRAMES / 2].as_secs_f64() * 1000.,
        latencies[FRAMES * 95 / 100 - 1].as_secs_f64() * 1000.
    );
    Ok(())
}
