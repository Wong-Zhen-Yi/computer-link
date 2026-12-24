//! The selected device's hardware, streamed to the launcher's dashboard.
//!
//! A `Load` or `LanLoad` connection asks the host to measure about every two
//! seconds and send each reading as a `HostLoad` plus a `HostHardware`
//! extension and a `HostActivity` extension on the control stream. The host
//! measures only while someone watches, and like previews it doesn't take the
//! desktop session slot. Every watcher shares one measuring task ([`Feed`]),
//! so NVML is queried at most once per reading however many launchers are watching.
//!
//! Measurements come from [`crate::hardware`]. Older hosts that only send
//! `HostLoad` still work: the extensions default to empty.

use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::{Semaphore, oneshot, watch};

use crate::hardware;
use crate::lan::Route;
use crate::net::Traffic;
use crate::peer;
use crate::proto::{
    self, HostActivity, HostActivityPrecision, HostFans, HostHardware, HostJobs, HostLoad, Reply,
    Request,
};

/// How often the host measures.
const EVERY: Duration = Duration::from_secs(2);
/// The first reading waits this long, so CPU usage covers a real interval.
const FIRST_AFTER: Duration = Duration::from_millis(500);
/// How many viewers a host serves at once.
static SLOTS: Semaphore = Semaphore::const_new(8);
/// A host that sends nothing for this long has stopped.
const STALL: Duration = Duration::from_secs(10);
/// A watcher nobody has looked at for this long closes its connection.
const IDLE: Duration = Duration::from_secs(5);
/// A reading older than this isn't shown.
const STALE: Duration = Duration::from_secs(7);

/// One sample on the load stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub load: HostLoad,
    pub hardware: HostHardware,
    pub activity: HostActivity,
    pub fans: HostFans,
    pub activity_precision: HostActivityPrecision,
    pub jobs: HostJobs,
}

// Host

/// Sends the host's load to the viewer on `send` until the connection closes.
pub async fn serve(conn: quinn::Connection, mut send: quinn::SendStream) -> Result<()> {
    let Ok(_slot) = SLOTS.try_acquire() else {
        return tokio::time::timeout(Duration::from_secs(2), async {
            let why = "too many viewers are watching this computer's load".to_owned();
            proto::write_msg(&mut send, &Reply::Refused(why)).await?;
            send.finish()?;
            let _ = send.stopped().await;
            anyhow::Ok(())
        })
        .await?;
    };
    let feed = Feed::shared(&MEASURING, FIRST_AFTER, EVERY, Meter::new);
    let mut readings = feed.readings.clone();
    let result = async {
        proto::write_msg(&mut send, &Reply::Load).await?;
        loop {
            // A watcher that joins a running feed gets its latest reading at
            // once instead of waiting for the next.
            let latest = readings.borrow_and_update().clone();
            if let Some(Reading {
                load,
                hardware,
                activity,
                fans,
                activity_precision,
                jobs,
            }) = latest
            {
                tokio::time::timeout(
                    STALL,
                    proto::write_load(
                        &mut send,
                        &load,
                        &hardware,
                        &activity,
                        &fans,
                        &activity_precision,
                        &jobs,
                    ),
                )
                .await
                .context("the viewer stopped reading")??;
            }
            tokio::select! {
                changed = readings.changed() => {
                    if changed.is_err() {
                        bail!("the host stopped measuring");
                    }
                }
                _ = conn.closed() => return Ok(()),
            }
        }
    }
    .await;
    drop(feed);
    if conn.close_reason().is_some() {
        return Ok(());
    }
    result
}

/// The feed every load watcher on this host shares.
static MEASURING: Mutex<Weak<Feed<Reading>>> = Mutex::new(Weak::new());

/// Readings taken by one background task and shared by every watcher. The
/// task starts with the first watcher and stops when the last one drops its
/// `Arc`.
struct Feed<T> {
    readings: watch::Receiver<Option<T>>,
    task: tokio::task::JoinHandle<()>,
}

impl<T: Clone + Send + Sync + 'static> Feed<T> {
    /// The running feed in `slot`, or a new one that takes a reading after
    /// `first_after` and then every `every`. `start` makes the reader, once,
    /// inside the feed's task.
    fn shared<S, R, F>(
        slot: &Mutex<Weak<Feed<T>>>,
        first_after: Duration,
        every: Duration,
        start: S,
    ) -> Arc<Feed<T>>
    where
        S: FnOnce() -> R + Send + 'static,
        R: Future<Output = F> + Send,
        F: Reader<T>,
    {
        let mut slot = slot.lock().unwrap();
        if let Some(feed) = slot.upgrade() {
            return feed;
        }
        let (tx, readings) = watch::channel(None);
        let task = tokio::spawn(async move {
            let mut reader = start().await;
            let mut wait = first_after;
            loop {
                tokio::time::sleep(wait).await;
                wait = every;
                let reading = reader.read().await;
                if tx.send(Some(reading)).is_err() {
                    return;
                }
            }
        });
        let feed = Arc::new(Feed { readings, task });
        *slot = Arc::downgrade(&feed);
        feed
    }
}

impl<T> Drop for Feed<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Takes one reading for a [`Feed`].
trait Reader<T>: Send + 'static {
    fn read(&mut self) -> impl Future<Output = T> + Send;
}

impl Reader<Reading> for Meter {
    fn read(&mut self) -> impl Future<Output = Reading> + Send {
        Meter::read(self)
    }
}

/// What the host measures with, found once per feed. Runs on blocking threads
/// so OS/sensor/process probes never stall Tokio's 2-worker host runtime.
struct Meter {
    sampler: Option<hardware::Sampler>,
}

impl Meter {
    async fn new() -> Self {
        // CPU %, network and RAPL need a prior counter. Take a baseline here so
        // the first published reading (after FIRST_AFTER) already has deltas,
        // including when the feed restarts after the last watcher leaves.
        let sampler = tokio::task::spawn_blocking(|| {
            let mut sampler = hardware::Sampler::default();
            let _ = sampler.sample();
            sampler
        })
        .await
        .unwrap_or_default();
        Self {
            sampler: Some(sampler),
        }
    }

    async fn read(&mut self) -> Reading {
        let mut sampler = self.sampler.take().unwrap_or_default();
        let (sampler, reading) = tokio::task::spawn_blocking(move || {
            let (load, hardware, activity, fans, activity_precision) = sampler.sample().to_host();
            let jobs = HostJobs {
                jobs: crate::activity::registered_jobs(),
            };
            (
                sampler,
                Reading {
                    load,
                    hardware,
                    activity,
                    fans,
                    activity_precision,
                    jobs,
                },
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                hardware::Sampler::default(),
                Reading {
                    load: HostLoad::default(),
                    hardware: HostHardware::default(),
                    activity: HostActivity::default(),
                    fans: HostFans::default(),
                    activity_precision: HostActivityPrecision::default(),
                    jobs: HostJobs::default(),
                },
            )
        });
        self.sampler = Some(sampler);
        reading
    }
}

// Viewer

struct Shared {
    load: Option<(Reading, Arc<hardware::Snapshot>, Instant)>,
    /// When the launcher last showed the reading.
    wanted: Instant,
}

fn snapshot_from(reading: &Reading) -> Arc<hardware::Snapshot> {
    Arc::new(hardware::Snapshot::from_host(
        reading.load,
        reading.hardware.clone(),
        reading.activity.clone(),
        reading.fans.clone(),
        reading.activity_precision.clone(),
    ))
}

/// Keeps a connection open that reads one host's load while the launcher
/// shows it. Dropping it closes the connection.
pub struct Watcher {
    shared: Arc<Mutex<Shared>>,
    wake: Arc<tokio::sync::Notify>,
    _stop: oneshot::Sender<()>,
}

impl Watcher {
    pub fn start(
        rt: &tokio::runtime::Handle,
        device: String,
        port: u16,
        route: Route,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            load: None,
            wanted: Instant::now(),
        }));
        let wake = Arc::new(tokio::sync::Notify::new());
        let (stop, stopped) = oneshot::channel();
        rt.spawn(run(
            device,
            port,
            route,
            shared.clone(),
            wake.clone(),
            Box::new(repaint),
            stopped,
        ));
        Self {
            shared,
            wake,
            _stop: stop,
        }
    }

    /// The latest pre-built snapshot, unless it is old. Calling it says the
    /// reading is on screen; a watcher that isn't asked for a few seconds
    /// disconnects until it is.
    pub fn latest_snapshot(&self) -> Option<Arc<hardware::Snapshot>> {
        let mut shared = self.shared.lock().unwrap();
        let was_idle = shared.wanted.elapsed() > IDLE;
        shared.wanted = Instant::now();
        let out = shared
            .load
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < STALE)
            .map(|(_, snap, _)| Arc::clone(snap));
        drop(shared);
        if was_idle {
            self.wake.notify_one();
        }
        out
    }

    /// Applies a refreshed fan list from a `SetFan` reply so the UI reflects
    /// the new speed immediately without waiting for the next load sample.
    pub fn update_fans(&self, fans: HostFans) {
        let mut shared = self.shared.lock().unwrap();
        if let Some((reading, snap, _)) = shared.load.as_mut() {
            reading.fans = fans;
            *snap = snapshot_from(reading);
        }
    }
}

type Repaint = Box<dyn Fn() + Send + Sync>;

/// Keeps a load connection open, reconnecting after failures, until the
/// `Watcher` is dropped.
async fn run(
    device: String,
    port: u16,
    route: Route,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<tokio::sync::Notify>,
    repaint: Repaint,
    mut stop: oneshot::Receiver<()>,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        while shared.lock().unwrap().wanted.elapsed() > IDLE {
            let notified = wake.notified();
            if shared.lock().unwrap().wanted.elapsed() <= IDLE {
                break;
            }
            tokio::select! {
                _ = notified => {}
                _ = &mut stop => return,
            }
        }
        let started = Instant::now();
        let result = tokio::select! {
            result = watch(&device, port, route, &shared, &repaint) => result,
            _ = &mut stop => return,
        };
        // `Ok` means nobody was looking: start again once someone is.
        let Err(e) = result else { continue };
        log::debug!("load of {device}: {e:#}");
        if started.elapsed() > Duration::from_secs(30) {
            wait = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = &mut stop => return,
        }
        // Older hosts don't know the request, so retries slow down to one
        // every half minute.
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// One load connection. Returns `Ok` when the launcher stopped showing it.
async fn watch(
    device: &str,
    port: u16,
    route: Route,
    shared: &Mutex<Shared>,
    repaint: &Repaint,
) -> Result<()> {
    let opened = peer::open_route(device, port, route, Traffic::Desktop).await?;
    let request = match opened.ticket {
        Some(ticket) => Request::LanLoad { ticket },
        None => Request::Load,
    };
    let (_send, mut recv) = peer::open_control_stream(&opened.conn, request).await?;
    const OLD_HOST: &str = "this host doesn't report its load; update Computer Link on it";
    let reply = tokio::time::timeout(Duration::from_secs(10), proto::read_msg(&mut recv))
        .await
        .context("the host did not answer")?
        .context(OLD_HOST)?;
    match reply {
        Some(Reply::Load) => {}
        Some(Reply::Refused(why)) => bail!("{why}"),
        _ => bail!(OLD_HOST),
    }
    loop {
        let Some((load, hardware, activity, fans, activity_precision, jobs)) =
            tokio::time::timeout(STALL, proto::read_load(&mut recv))
                .await
                .context("the host stopped sending its load")??
        else {
            bail!("the host stopped sending its load");
        };
        let reading = Reading {
            load,
            hardware,
            activity,
            fans,
            activity_precision,
            jobs,
        };
        let snap = snapshot_from(&reading);
        let idle = {
            let mut shared = shared.lock().unwrap();
            shared.load = Some((reading, snap, Instant::now()));
            shared.wanted.elapsed() > IDLE
        };
        if idle {
            opened.close_gracefully(b"load hidden").await;
            return Ok(());
        }
        repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn measures_this_computers_cpu() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let reading = rt.block_on(async {
            let mut meter = Meter::new().await;
            let _ = meter.read().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            meter.read().await
        });
        assert!(
            reading.load.cpu_percent.is_some_and(|p| p <= 100),
            "{reading:?}"
        );
        assert!(reading.hardware.memory_total.is_some());
    }

    /// Priming in `Meter::new` plus the feed's half-second wait means the first
    /// published sample already has CPU %; without priming it would be blank.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn the_first_reading_after_a_short_wait_has_cpu_usage() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let reading = rt.block_on(async {
            let mut meter = Meter::new().await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            meter.read().await
        });
        assert!(
            reading.load.cpu_percent.is_some_and(|p| p <= 100),
            "expected CPU percent on the first published-style reading: {reading:?}"
        );
    }

    /// Counts its readings, and says which one each was.
    struct Counting(Arc<std::sync::atomic::AtomicUsize>);

    impl Reader<usize> for Counting {
        fn read(&mut self) -> impl Future<Output = usize> + Send {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            async move { n }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watchers_share_one_feed_that_stops_with_the_last() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static SLOT: Mutex<Weak<Feed<usize>>> = Mutex::new(Weak::new());
        const FIRST: Duration = Duration::from_millis(10);
        const EVERY: Duration = Duration::from_millis(50);
        let reads = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let start = || {
            let (reads, starts) = (reads.clone(), starts.clone());
            move || {
                starts.fetch_add(1, SeqCst);
                async move { Counting(reads) }
            }
        };

        let first = Feed::shared(&SLOT, FIRST, EVERY, start());
        let second = Feed::shared(&SLOT, FIRST, EVERY, start());
        assert!(
            Arc::ptr_eq(&first, &second),
            "the second watcher joins the feed"
        );
        let (mut a, mut b) = (first.readings.clone(), second.readings.clone());
        tokio::time::timeout(Duration::from_secs(2), a.changed())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), b.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*a.borrow(), *b.borrow(), "both see the same reading");

        // Two watchers, one reader: about one reading per period, not two.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let taken = reads.load(SeqCst);
        assert!((2..=9).contains(&taken), "{taken} readings in ~310 ms");
        assert_eq!(starts.load(SeqCst), 1);

        // The last watcher leaving stops the measuring.
        drop(first);
        assert!(
            SLOT.lock().unwrap().upgrade().is_some(),
            "one watcher is left"
        );
        drop(second);
        assert!(SLOT.lock().unwrap().upgrade().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let stopped_at = reads.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            reads.load(SeqCst),
            stopped_at,
            "no readings after the last watcher"
        );

        // The next watcher starts a new feed.
        let third = Feed::shared(&SLOT, FIRST, EVERY, start());
        tokio::time::timeout(Duration::from_secs(2), third.readings.clone().changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(starts.load(SeqCst), 2);
        drop(third);
    }

    #[test]
    fn older_hosts_without_the_hardware_extension_still_decode() {
        let load = HostLoad {
            cpu_percent: Some(40),
            cpu_celsius: Some(55),
            gpu_percent: Some(12),
            gpu_celsius: Some(60),
        };
        let body = postcard::to_stdvec(&load).unwrap();
        let (decoded, hardware): (HostLoad, HostHardware) = {
            let (msg, rest) = postcard::take_from_bytes(&body).unwrap();
            let ext = if rest.is_empty() {
                HostHardware::default()
            } else {
                postcard::from_bytes(rest).unwrap_or_default()
            };
            (msg, ext)
        };
        assert_eq!(decoded, load);
        assert_eq!(hardware, HostHardware::default());
        let snap = hardware::Snapshot::from_host(
            decoded,
            hardware,
            HostActivity::default(),
            HostFans::default(),
            HostActivityPrecision::default(),
        );
        assert_eq!(snap.cpu_percent, Some(40));
        assert_eq!(snap.gpus.len(), 1);
        assert_eq!(snap.gpus[0].percent, Some(12));
    }
}
