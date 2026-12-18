use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;
pub(super) const SAMPLES: usize = 48 * 60; // three 20 ms packets

#[derive(Default)]
pub(super) struct Pcm(pub(super) Mutex<(VecDeque<i32>, Option<Instant>)>);

impl Pcm {
    pub(super) fn push(&self, bytes: &[u8]) {
        let mut state = self.0.lock().unwrap();
        let (samples, last) = &mut *state;
        if last.is_some_and(|at| at.elapsed() > Duration::from_millis(60)) {
            samples.clear();
        }
        *last = Some(Instant::now());
        samples.extend(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i32::from(i16::from_le_bytes(*b)) << 16),
        );
        samples.drain(..samples.len().saturating_sub(SAMPLES));
    }
}

impl Pcm {
    pub(super) fn capture(&self, output: &mut [i32]) {
        let mut state = self.0.lock().unwrap();
        let (samples, last) = &mut *state;
        if last.is_some_and(|at| at.elapsed() > Duration::from_millis(60)) {
            samples.clear();
        }
        for sample in output {
            *sample = samples.pop_front().unwrap_or(0);
        }
    }
}

pub(super) fn pcm_sink(pcm: Arc<Pcm>, lifetime: impl Send + Sync + 'static) -> gst::Element {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("rate", 48000i32)
        .field("channels", 1i32)
        .build();
    AppSink::builder()
        .caps(&caps)
        .callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    // Dropping the callbacks also closes the device's lifetime channel.
                    let _keep_alive = &lifetime;
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let data = sample
                        .buffer()
                        .ok_or(gst::FlowError::Error)?
                        .map_readable()
                        .map_err(|_| gst::FlowError::Error)?;
                    pcm.push(&data);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        )
        .build()
        .upcast()
}
