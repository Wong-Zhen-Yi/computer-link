//! `computer-link-input.exe`: plays the Computer Link host's mouse and
//! keyboard events with administrator rights.
//!
//! Windows ignores input from an ordinary program while the pointer or focus
//! is on a window with higher rights, such as Task Manager or a Windows
//! Security prompt. The host therefore starts this through a scheduled task
//! for the length of a desktop session, and it does nothing else.
//!
//! `build.rs` compiles this file by itself with `rustc`, and Computer Link
//! embeds the result. It uses only `std` and Windows' own libraries, so it
//! never loads a DLL from a folder an ordinary program can write to.
//!
//! Arguments: the wire version, the user's SID and the only program allowed to
//! connect. They are part of the scheduled task, which only an administrator
//! can change.

#![windows_subsystem = "windows"]

mod wire;

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

type Handle = *mut c_void;

/// How long to wait for the host that asked for this helper.
const CONNECT_WITHIN: Duration = Duration::from_secs(15);

const PIPE_ACCESS_DUPLEX: u32 = 3;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
const ERROR_PIPE_CONNECTED: u32 = 535;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TOKEN_QUERY: u32 = 8;
const TOKEN_ELEVATION: u32 = 20;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    data: u32,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyInput {
    key: u16,
    scan: u16,
    flags: u32,
    time: u32,
    extra: usize,
}

#[repr(C)]
union Payload {
    mouse: MouseInput,
    key: KeyInput,
}

#[repr(C)]
struct Input {
    kind: u32,
    payload: Payload,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        info: *mut c_void,
        length: u32,
        needed: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer: u32,
        in_buffer: u32,
        timeout: u32,
        security: *const SecurityAttributes,
    ) -> Handle;
    fn ConnectNamedPipe(pipe: Handle, overlapped: *mut c_void) -> i32;
    fn DisconnectNamedPipe(pipe: Handle) -> i32;
    fn GetNamedPipeClientProcessId(pipe: Handle, pid: *mut u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        name: *mut u16,
        length: *mut u32,
    ) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetLastError() -> u32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Without administrator rights this could do no more than the host itself.
fn elevated() -> bool {
    let mut token = std::ptr::null_mut();
    let (mut on, mut needed) = (0u32, 0);
    // SAFETY: every pointer is to a live local, and the token is closed.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let ok = GetTokenInformation(
            token,
            TOKEN_ELEVATION,
            (&raw mut on).cast(),
            4,
            &mut needed,
        );
        CloseHandle(token);
        ok != 0 && on != 0
    }
}

/// Opens the pipe for `sid` alone. The label lets that user's ordinary
/// programs reach it. A helper that is still closing holds the name briefly.
fn open_pipe(sid: &str) -> Option<Handle> {
    let access = wide(&format!("D:P(A;;GRGW;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;ME)"));
    let name = wide(&format!(r"\\.\pipe\computer-link-input-{sid}"));
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: `access` is NUL-terminated and `descriptor` receives a buffer
    // that is kept until the process exits.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return None;
    }
    let security = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor,
        inherit: 0,
    };
    for _ in 0..50 {
        // SAFETY: the name and security attributes outlive the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                64 * 1024,
                0,
                &security,
            )
        };
        if pipe as isize != -1 {
            return Some(pipe);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Whether the connected program is the installed host.
fn is_host(pipe: Handle, host: &str) -> bool {
    let mut pid = 0;
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: every pointer is to a live local, and the process is closed.
    let ok = unsafe {
        if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 {
            return false;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length);
        CloseHandle(process);
        ok
    };
    ok != 0
        && String::from_utf16_lossy(&path[..length as usize]).to_lowercase() == host.to_lowercase()
}

fn play(events: &[wire::Event], inputs: &mut Vec<Input>) {
    inputs.clear();
    inputs.extend(events.iter().map(|event| {
        if event.keyboard {
            Input {
                kind: 1,
                payload: Payload {
                    key: KeyInput {
                        key: 0,
                        scan: event.data as u16,
                        flags: event.flags,
                        time: 0,
                        extra: 0,
                    },
                },
            }
        } else {
            Input {
                kind: 0,
                payload: Payload {
                    mouse: MouseInput {
                        dx: event.dx,
                        dy: event.dy,
                        data: event.data,
                        flags: event.flags,
                        time: 0,
                        extra: 0,
                    },
                },
            }
        }
    }));
    if !inputs.is_empty() {
        // SAFETY: `inputs` holds that many valid records for the call.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<Input>() as i32,
            )
        };
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, sid, host] = args.as_slice() else {
        return;
    };
    if *version != wire::VERSION.to_string() || !elevated() {
        return;
    }
    let Some(pipe) = open_pipe(sid) else { return };

    static CONNECTED: AtomicBool = AtomicBool::new(false);
    std::thread::spawn(|| {
        std::thread::sleep(CONNECT_WITHIN);
        if !CONNECTED.load(Ordering::Acquire) {
            std::process::exit(0);
        }
    });
    loop {
        // SAFETY: `pipe` is this process's open pipe.
        let connected = unsafe {
            ConnectNamedPipe(pipe, std::ptr::null_mut()) != 0
                || GetLastError() == ERROR_PIPE_CONNECTED
        };
        if connected && is_host(pipe, host) {
            break;
        }
        // SAFETY: as above.
        unsafe { DisconnectNamedPipe(pipe) };
        std::thread::sleep(Duration::from_millis(50));
    }
    CONNECTED.store(true, Ordering::Release);

    // SAFETY: `pipe` is open and nothing else uses it from here on.
    let mut from = unsafe { File::from_raw_handle(pipe) };
    let (mut events, mut inputs) = (Vec::new(), Vec::new());
    // The host closes the pipe when the session ends.
    while wire::read(&mut from, &mut events).is_ok() {
        play(&events, &mut inputs);
    }
}
