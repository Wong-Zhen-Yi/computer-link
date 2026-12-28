use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use windows_registry::LOCAL_MACHINE;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, LocalFree};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TOKEN_USER, TokenElevationType,
    TokenElevationTypeDefault, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_KEYBOARD};

use super::wire::{self, Event};

/// The helper `build.rs` compiled, or nothing in a build made on another OS.
static PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/computer-link-input.exe"));
const FILE: &str = "computer-link-input.exe";
const TASK: &str = "Computer Link Input";
/// Only an administrator can write here. It holds the installed task's
/// arguments, so an ordinary program can tell whether they still match.
const KEY: &str = r"SOFTWARE\Computer Link";
const VALUE: &str = "InputHelper";

/// How long one attempt to reach the helper lasts, and how soon after it began
/// another may start.
const ATTEMPT: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(30);

/// What setup should do about the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Ready,
    Missing,
    /// The account has no separate administrator rights to give the helper.
    NotNeeded,
    /// This program was not built on Windows.
    Unavailable,
}

pub fn setup_state(host: &Path) -> Result<Setup> {
    if installed(&arguments(host)?) {
        return Ok(Setup::Ready);
    }
    if PROGRAM.is_empty() {
        return Ok(Setup::Unavailable);
    }
    Ok(if single_rights()? {
        Setup::NotNeeded
    } else {
        Setup::Missing
    })
}

pub fn program() -> &'static [u8] {
    PROGRAM
}

/// The task's arguments, which `main.rs` describes.
fn arguments(host: &Path) -> Result<String> {
    Ok(format!(
        "{} {} \"{}\"",
        wire::VERSION,
        user_sid()?,
        host.display()
    ))
}

fn installed_program() -> Option<PathBuf> {
    let folder = LOCAL_MACHINE
        .open(r"SOFTWARE\Microsoft\Windows\CurrentVersion")
        .and_then(|key| key.get_string("ProgramFilesDir"))
        .ok()?;
    Some(Path::new(&folder).join("Computer Link").join(FILE))
}

fn installed(arguments: &str) -> bool {
    LOCAL_MACHINE
        .open(KEY)
        .and_then(|key| key.get_string(VALUE))
        .is_ok_and(|saved| saved == arguments)
        && installed_program().is_some_and(|path| path.is_file())
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Shared by both scripts. The folder comes from Windows, not from
/// `%ProgramFiles%`, which the user's own environment can override.
fn script_start() -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $dir = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'Computer Link'\n\
         $exe = Join-Path $dir '{FILE}'\n\
         $key = 'HKLM:\\{KEY}'\n\
         Remove-ItemProperty $key '{VALUE}' -ErrorAction SilentlyContinue\n\
         Unregister-ScheduledTask '{TASK}' -Confirm:$false -ErrorAction SilentlyContinue\n\
         Get-Process computer-link-input -ErrorAction SilentlyContinue | \
         Stop-Process -Force -PassThru | Wait-Process -Timeout 5\n"
    )
}

/// The PowerShell script that installs the helper from `staged` when run as an
/// administrator. It refuses a file that was changed after it was written.
pub fn install_script(host: &Path, staged: &Path) -> Result<String> {
    let hash: String = ring::digest::digest(&ring::digest::SHA256, PROGRAM)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    Ok(format!(
        "{start}New-Item -ItemType Directory -Force $dir | Out-Null\n\
         Copy-Item -LiteralPath {staged} $exe -Force\n\
         if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne '{hash}') \
         {{ Remove-Item $exe -Force; exit 1 }}\n\
         $arguments = {arguments}\n\
         $action = New-ScheduledTaskAction -Execute ('\"' + $exe + '\"') -Argument $arguments\n\
         $principal = New-ScheduledTaskPrincipal -UserId {sid} -LogonType Interactive \
         -RunLevel Highest\n\
         $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries \
         -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) \
         -MultipleInstances Parallel -Priority 4\n\
         Register-ScheduledTask '{TASK}' -Action $action -Principal $principal \
         -Settings $settings -Force | Out-Null\n\
         New-Item $key -Force | Out-Null\n\
         New-ItemProperty $key '{VALUE}' -Value $arguments -Force | Out-Null\n",
        start = script_start(),
        staged = quoted(&staged.display().to_string()),
        arguments = quoted(&arguments(host)?),
        sid = quoted(&user_sid()?),
    ))
}

/// The script that removes the helper, or `None` when it isn't installed.
pub fn remove_script() -> Option<String> {
    let found = installed_program().is_some_and(|path| path.is_file())
        || LOCAL_MACHINE
            .open(KEY)
            .and_then(|key| key.get_string(VALUE))
            .is_ok();
    found.then(|| {
        format!(
            "{}Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue\n\
             Remove-Item $key -Force -ErrorAction SilentlyContinue\n",
            script_start()
        )
    })
}

/// Runs `read` with this process's token.
fn with_token<T>(read: impl FnOnce(HANDLE) -> Result<T>) -> Result<T> {
    let mut token = std::ptr::null_mut();
    // SAFETY: `token` is a live local and is closed below.
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    ensure!(opened != 0, "could not open the process token");
    let result = read(token);
    // SAFETY: the token opened above.
    unsafe { CloseHandle(token) };
    result
}

fn user_sid() -> Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    with_token(|token| {
        // Aligned for TOKEN_USER, and larger than it plus the longest SID.
        let mut buffer = [0u64; 32];
        let mut needed = 0;
        let mut text = std::ptr::null_mut();
        // SAFETY: `buffer` is writable for its size, Windows fills it with a
        // TOKEN_USER, and `text` is a NUL-terminated string freed after use.
        unsafe {
            ensure!(
                GetTokenInformation(
                    token,
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer) as u32,
                    &mut needed,
                ) != 0,
                "could not read the current user"
            );
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            ensure!(
                ConvertSidToStringSidW(user.User.Sid, &mut text) != 0,
                "could not read the current user's SID"
            );
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    })
}

/// Whether this account has one set of rights: a standard user, or an
/// administrator with UAC off.
fn single_rights() -> Result<bool> {
    with_token(|token| {
        let mut kind: TOKEN_ELEVATION_TYPE = 0;
        let mut needed = 0;
        // SAFETY: `kind` is a live local of the size given.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevationType,
                (&raw mut kind).cast(),
                size_of_val(&kind) as u32,
                &mut needed,
            )
        };
        ensure!(ok != 0, "could not read this account's rights");
        Ok(kind == TokenElevationTypeDefault)
    })
}

enum Link {
    Off,
    Connecting(Receiver<File>),
    On(File),
}

/// The host's side of the helper. Until it answers, and whenever it is gone,
/// the caller plays the input itself.
pub struct Helper {
    link: Link,
    tried: Instant,
    events: Vec<Event>,
    bytes: Vec<u8>,
}

impl Helper {
    pub fn start() -> Self {
        Self {
            link: connect(),
            tried: Instant::now(),
            events: Vec::new(),
            bytes: Vec::new(),
        }
    }

    /// Hands `inputs` to the helper. Returns whether it took them.
    pub fn play(&mut self, inputs: &[INPUT]) -> bool {
        match &self.link {
            Link::Connecting(ready) => match ready.try_recv() {
                Ok(pipe) => {
                    log::info!("the input helper plays the viewer's mouse and keyboard");
                    self.link = Link::On(pipe);
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => self.link = Link::Off,
            },
            Link::Off if self.tried.elapsed() >= RETRY => {
                self.tried = Instant::now();
                self.link = connect();
            }
            _ => {}
        }
        let Link::On(pipe) = &mut self.link else {
            return false;
        };
        self.events.clear();
        self.events.extend(inputs.iter().map(event));
        wire::encode(&self.events, &mut self.bytes);
        if let Err(e) = pipe.write_all(&self.bytes) {
            log::warn!("the input helper stopped: {e}");
            self.link = Link::Off;
            return false;
        }
        true
    }
}

fn event(input: &INPUT) -> Event {
    // SAFETY: `type` says which member of the union was written.
    unsafe {
        if input.r#type == INPUT_KEYBOARD {
            let key = input.Anonymous.ki;
            Event {
                keyboard: true,
                dx: 0,
                dy: 0,
                data: key.wScan.into(),
                flags: key.dwFlags,
            }
        } else {
            let mouse = input.Anonymous.mi;
            Event {
                keyboard: false,
                dx: mouse.dx,
                dy: mouse.dy,
                data: mouse.mouseData,
                flags: mouse.dwFlags,
            }
        }
    }
}

/// Starts the installed helper and connects to it on another thread, so the
/// session's first input doesn't wait.
fn connect() -> Link {
    let sid = std::env::current_exe()
        .map_err(anyhow::Error::from)
        .and_then(|host| Ok((arguments(&host)?, user_sid()?)));
    let sid = match sid {
        Ok((arguments, sid)) if installed(&arguments) => sid,
        Ok(_) => {
            log::debug!("the input helper is not set up for this program");
            return Link::Off;
        }
        Err(e) => {
            log::debug!("could not look for the input helper: {e:#}");
            return Link::Off;
        }
    };
    let (send, ready) = channel();
    let spawned = std::thread::Builder::new()
        .name("input-helper".into())
        .spawn(move || match open(&sid) {
            Ok(pipe) => {
                let _ = send.send(pipe);
            }
            Err(e) => log::warn!(
                "windows with administrator rights will ignore the viewer: the input helper \
                 did not start: {e:#}"
            ),
        });
    match spawned {
        Ok(_) => Link::Connecting(ready),
        Err(_) => Link::Off,
    }
}

fn open(sid: &str) -> Result<File> {
    let helper = installed_program().context("it is not installed")?;
    let pipe = format!(r"\\.\pipe\computer-link-input-{sid}");
    let deadline = Instant::now() + ATTEMPT;
    let mut started = None;
    loop {
        let error = match OpenOptions::new()
            .read(true)
            .write(true)
            // SECURITY_IDENTIFICATION: the other side can't act as this user.
            .security_qos_flags(0x0001_0000)
            .open(&pipe)
        {
            Ok(file) if is_program(&file, &helper) => return Ok(file),
            Ok(_) => io::Error::other("another program owns its pipe"),
            Err(e) => e,
        };
        ensure!(Instant::now() < deadline, "{error}");
        // A busy pipe is the previous session's helper, about to exit.
        let busy = error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32);
        if !busy && started.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(4)) {
            started = Some(Instant::now());
            run_task()?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_task() -> Result<()> {
    let output = Command::new("schtasks")
        .args(["/Run", "/TN", TASK])
        .creation_flags(crate::CREATE_NO_WINDOW)
        .output()
        .context("could not run schtasks")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Whether the program at the other end of `pipe` is `program`.
fn is_program(pipe: &File, program: &Path) -> bool {
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    let mut pid = 0;
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: every pointer is to a live local, and the process is closed.
    let ok = unsafe {
        if GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) == 0 {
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
        && String::from_utf16_lossy(&path[..length as usize]).to_lowercase()
            == program.display().to_string().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_script_escapes_the_host_path() {
        let script =
            install_script(Path::new(r"C:\it's here\cl.exe"), Path::new(r"C:\t\h.exe")).unwrap();
        assert!(script.contains(r#""C:\it''s here\cl.exe"'"#), "{script}");
        assert!(script.contains(&user_sid().unwrap()));
    }

    /// Changes this computer, so each step runs only when asked for:
    ///
    /// - `INPUT_HELPER_TEST=install` and `remove` ask for administrator rights.
    /// - `INPUT_HELPER_TEST=X,Y` clicks there through the installed helper. Run
    ///   it on the desktop without administrator rights, over a window that has
    ///   them.
    #[test]
    #[ignore = "installs a scheduled task and clicks on the desktop"]
    fn clicks_through_the_installed_helper() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
            MOUSEEVENTF_MOVE, MOUSEINPUT,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
        };

        let host = std::env::current_exe().unwrap();
        let elevated = |script: String| {
            let encoded = crate::config::encoded_command(&script);
            let status = Command::new("powershell")
                .args(["-NoProfile", "-Command"])
                .arg(format!(
                    "$p = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList \
                     '-NoProfile', '-EncodedCommand', '{encoded}'; exit $p.ExitCode"
                ))
                .status();
            assert!(status.unwrap().success());
        };
        match std::env::var("INPUT_HELPER_TEST").unwrap().as_str() {
            "install" => {
                let dir = tempfile::tempdir().unwrap();
                let staged = dir.path().join(FILE);
                std::fs::write(&staged, PROGRAM).unwrap();
                elevated(install_script(&host, &staged).unwrap());
                assert_eq!(setup_state(&host).unwrap(), Setup::Ready);
            }
            "remove" => {
                elevated(remove_script().unwrap());
                assert!(remove_script().is_none());
            }
            at => {
                let (x, y) = at.split_once(',').unwrap();
                let (x, y): (i32, i32) = (x.parse().unwrap(), y.parse().unwrap());
                // SAFETY: GetSystemMetrics has no preconditions.
                let (width, height) =
                    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
                let mouse = |dx, dy, flags| INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: 0,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                let mut helper = Helper::start();
                let started = Instant::now();
                while !helper.play(&[mouse(
                    x * 65535 / (width - 1),
                    y * 65535 / (height - 1),
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                )]) {
                    assert!(started.elapsed() < ATTEMPT, "the helper did not answer");
                    std::thread::sleep(Duration::from_millis(10));
                }
                println!("the helper answered after {:?}", started.elapsed());
                assert!(helper.play(&[
                    mouse(0, 0, MOUSEEVENTF_LEFTDOWN),
                    mouse(0, 0, MOUSEEVENTF_LEFTUP),
                ]));
            }
        }
    }
}
