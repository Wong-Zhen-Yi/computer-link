//! A coarse Windows clock can make a 16.7 ms capture deadline span two
//! 15.6 ms ticks, followed by a burst of frames as the source catches up.
//! Request finer wakeups without adding a pacing queue or changing the stream.

use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

const PERIOD_MS: u32 = 1;

pub(super) struct CaptureTimer(());

impl CaptureTimer {
    pub(super) fn request() -> Option<Self> {
        // SAFETY: WinMM takes a period in milliseconds. Every successful
        // request is paired with the same period in Drop, including on error.
        let result = unsafe { timeBeginPeriod(PERIOD_MS) };
        if result != 0 {
            log::debug!("Windows declined the capture timer request ({result})");
            return None;
        }
        Some(Self(()))
    }
}

impl Drop for CaptureTimer {
    fn drop(&mut self) {
        // SAFETY: Only a successful request constructs a guard.
        unsafe { timeEndPeriod(PERIOD_MS) };
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires an idle Windows desktop with D3D11 screen capture"]
fn sixty_fps_capture_avoids_coarse_timer_bursts() -> anyhow::Result<()> {
    use crate::media;
    use gstreamer::{self as gst, prelude::*};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    media::init()?;
    let _timer = CaptureTimer::request().expect("1 ms timer request");
    let mut pipe = media::Pipe::parse(
        "d3d11screencapturesrc name=cap ! video/x-raw(memory:D3D11Memory),framerate=60/1 ! fakesink sync=false",
    )?;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let times = arrivals.clone();
    pipe.get("cap")?
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            times.lock().unwrap().push(Instant::now());
            gst::PadProbeReturn::Ok
        })
        .expect("capture probe");
    pipe.start("cadence test", |e| eprintln!("{e}"))?;
    std::thread::sleep(Duration::from_secs(5));
    drop(pipe);

    // Ignore setup. On a coarse timer we observed ~10% of intervals over
    // 25 ms, interleaved with short catch-up bursts below 8 ms.
    let arrivals = arrivals.lock().unwrap();
    let gaps: Vec<_> = arrivals.windows(2).skip(30).map(|w| w[1] - w[0]).collect();
    let short = gaps
        .iter()
        .filter(|&&d| d < Duration::from_millis(8))
        .count();
    let long = gaps
        .iter()
        .filter(|&&d| d > Duration::from_millis(25))
        .count();
    eprintln!("{} intervals, {short} short, {long} long", gaps.len());
    assert!(gaps.len() >= 180);
    assert!(short * 20 < gaps.len() && long * 20 < gaps.len());
    Ok(())
}
