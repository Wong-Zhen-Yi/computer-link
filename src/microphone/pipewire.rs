//! Minimal PipeWire 0.3 stream ABI. Load on demand so viewing and ordinary
//! hosting still work on PulseAudio-only machines.
use super::pcm::{Pcm, pcm_sink};
use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;
use std::sync::{Arc, OnceLock};
use tokio::sync::mpsc;

type Ptr = *mut c_void;
type Callback = Option<unsafe extern "C" fn()>;
#[repr(C)]
struct Events {
    version: u32,
    destroy: Callback,
    state_changed: unsafe extern "C" fn(Ptr, i32, i32, *const c_char),
    unused: [Callback; 5],
    process: unsafe extern "C" fn(Ptr),
    tail: [Callback; 3],
}
#[repr(C)]
struct Buffer {
    buffer: *mut SpaBuffer,
    user_data: Ptr,
    size: u64,
    requested: u64,
}
#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: Ptr,
    datas: *mut Data,
}
#[repr(C)]
struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    offset: u32,
    maxsize: u32,
    data: *mut i32,
    chunk: *mut Chunk,
}
#[repr(C)]
struct Chunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

// spa_format_audio_raw_build(EnumFormat, S32_LE, 48000, [MONO]).
// Each property has a key, flags, POD size/type, value and 8-byte padding.
#[repr(align(8))]
struct Format([u32; 42]);
static FORMAT: Format = Format([
    160, 15, 262147, 3, 1, 0, 4, 3, 1, 0, 2, 0, 4, 3, 1, 0, // audio/raw
    65537, 0, 4, 3, 267, 0, // SPA_AUDIO_FORMAT_S32_LE
    65539, 0, 4, 4, 48000, 0, 65540, 0, 4, 4, 1, 0, 65541, 0, 12, 13, 4, 3, 2, 0,
]);
static EVENTS: Events = Events {
    version: 2,
    destroy: None,
    state_changed,
    unused: [None; 5],
    process,
    tail: [None; 3],
};

struct Source {
    thread: Ptr,
    stream: Ptr,
    started: bool,
    stop: unsafe extern "C" fn(Ptr),
    destroy_thread: unsafe extern "C" fn(Ptr),
    destroy_stream: unsafe extern "C" fn(Ptr),
    callbacks: Arc<Callbacks>,
}
struct Callbacks {
    stream: std::sync::atomic::AtomicPtr<c_void>,
    dequeue: unsafe extern "C" fn(Ptr) -> *mut Buffer,
    queue: unsafe extern "C" fn(Ptr, *mut Buffer) -> i32,
    pcm: Arc<Pcm>,
    errors: mpsc::Sender<String>,
    ready: std::sync::mpsc::SyncSender<bool>,
}
// Callbacks only use the separately allocated shared state. The owning
// GStreamer sink stops the loop before destroying the stream and state.
unsafe impl Send for Source {}
unsafe impl Sync for Source {}
impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                (self.stop)(self.thread);
            }
            if !self.stream.is_null() {
                (self.destroy_stream)(self.stream);
            }
            if !self.thread.is_null() {
                (self.destroy_thread)(self.thread);
            }
        }
    }
}

unsafe extern "C" fn state_changed(user: Ptr, old: i32, state: i32, _: *const c_char) {
    let source = unsafe { &*user.cast::<Callbacks>() };
    if state >= 2 {
        // PAUSED means the virtual source has been registered. No recording
        // application has to be connected yet.
        let _ = source.ready.try_send(true);
    } else if state < 0 || (state == 0 && old > 0) {
        let _ = source.ready.try_send(false);
        let _ = source
            .errors
            .try_send("PipeWire microphone disconnected".into());
    }
}
unsafe extern "C" fn process(user: Ptr) {
    // MAP_BUFFERS gives us a mapped, writable audio plane until queue_buffer.
    unsafe {
        let source = &*user.cast::<Callbacks>();
        let stream = source.stream.load(std::sync::atomic::Ordering::Acquire);
        let Some(buffer) = (source.dequeue)(stream).as_mut() else {
            return;
        };
        let spa = &*buffer.buffer;
        if spa.n_datas > 0 {
            let plane = &*spa.datas;
            if !plane.data.is_null() && !plane.chunk.is_null() {
                let frames = if buffer.requested == 0 {
                    1024
                } else {
                    buffer.requested
                };
                let frames = frames.min(u64::from(plane.maxsize / 4));
                let audio = std::slice::from_raw_parts_mut(plane.data, frames as usize);
                source.pcm.capture(audio);
                #[cfg(target_endian = "big")]
                for sample in audio {
                    *sample = sample.to_le();
                }
                *plane.chunk = Chunk {
                    offset: 0,
                    size: frames as u32 * 4,
                    stride: 4,
                    flags: 0,
                };
                buffer.size = frames;
            }
        }
        (source.queue)(stream, buffer);
    }
}

pub(super) fn sink(errors: mpsc::Sender<String>) -> Result<gstreamer::Element> {
    static LIB: OnceLock<Result<Library, String>> = OnceLock::new();
    let pcm = Arc::new(Pcm::default());
    unsafe {
        let lib = LIB
            .get_or_init(|| Library::new("libpipewire-0.3.so.0").map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("PipeWire is required for microphone sharing: {e}"))?;
        let version =
            lib.get::<unsafe extern "C" fn() -> *const c_char>(b"pw_get_library_version")?;
        let version = CStr::from_ptr(version()).to_str()?;
        let mut parts = version.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
        ensure!(
            [parts.next(), parts.next(), parts.next()] >= [Some(0), Some(3), Some(50)],
            "PipeWire 0.3.50 or later is required"
        );
        let init = lib.get::<unsafe extern "C" fn(*mut i32, *mut *mut *mut c_char)>(b"pw_init")?;
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| init(null_mut(), null_mut()));
        let new_loop =
            lib.get::<unsafe extern "C" fn(*const c_char, Ptr) -> Ptr>(b"pw_thread_loop_new")?;
        let get_loop = lib.get::<unsafe extern "C" fn(Ptr) -> Ptr>(b"pw_thread_loop_get_loop")?;
        let start = lib.get::<unsafe extern "C" fn(Ptr) -> i32>(b"pw_thread_loop_start")?;
        let properties =
            lib.get::<unsafe extern "C" fn(*const c_char) -> Ptr>(b"pw_properties_new_string")?;
        let new_stream =
            lib.get::<unsafe extern "C" fn(Ptr, *const c_char, Ptr, *const Events, Ptr) -> Ptr>(
                b"pw_stream_new_simple",
            )?;
        let connect = lib
            .get::<unsafe extern "C" fn(Ptr, i32, u32, u32, *const *const u32, u32) -> i32>(
                b"pw_stream_connect",
            )?;
        let (ready, registered) = std::sync::mpsc::sync_channel(1);
        let mut source = Source {
            thread: null_mut(),
            stream: null_mut(),
            started: false,

            stop: *lib.get(b"pw_thread_loop_stop")?,
            destroy_thread: *lib.get(b"pw_thread_loop_destroy")?,
            destroy_stream: *lib.get(b"pw_stream_destroy")?,
            callbacks: Arc::new(Callbacks {
                stream: std::sync::atomic::AtomicPtr::new(null_mut()),
                ready,
                pcm: pcm.clone(),
                errors,
                dequeue: *lib.get(b"pw_stream_dequeue_buffer")?,
                queue: *lib.get(b"pw_stream_queue_buffer")?,
            }),
        };
        let name = c"Computer Link Microphone".as_ptr();
        source.thread = new_loop(c"cl-mic".as_ptr(), null_mut());
        ensure!(!source.thread.is_null(), "cannot create PipeWire loop");
        let props=properties(c"media.type=Audio media.class=Audio/Source node.virtual=true node.name=computer_link_mic node.description=\"Computer Link Microphone\" priority.session=1".as_ptr());
        ensure!(!props.is_null(), "cannot create PipeWire properties");
        let user = Arc::as_ptr(&source.callbacks).cast_mut().cast();
        source.stream = new_stream(get_loop(source.thread), name, props, &EVENTS, user);
        ensure!(!source.stream.is_null(), "cannot create PipeWire source");
        source
            .callbacks
            .stream
            .store(source.stream, std::sync::atomic::Ordering::Release);
        // PW_DIRECTION_OUTPUT, PW_ID_ANY, PW_STREAM_FLAG_MAP_BUFFERS
        let result = connect(source.stream, 1, u32::MAX, 4, &FORMAT.0.as_ptr(), 1);
        if result < 0 {
            return Err(std::io::Error::from_raw_os_error(-result))
                .context("cannot publish PipeWire microphone");
        }
        ensure!(start(source.thread) >= 0, "cannot start PipeWire loop");
        source.started = true;
        ensure!(
            registered.recv_timeout(std::time::Duration::from_secs(2)) == Ok(true),
            "PipeWire did not register the virtual microphone"
        );
        Ok(pcm_sink(pcm, source))
    }
}
