//! `cl config`: checks what Computer Link needs on this computer and sets up what it can.
//!
//! Computer Link's own per-user files (the installed copy, terminal command, startup
//! entry and Chrome companion) are set up without asking. System changes, such
//! as installing packages, signing in to Tailscale or opening the firewall,
//! are shown first and run only after a yes, or with `--yes`.

use std::ffi::OsString;
use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Result, bail};

use crate::profile::Profile;
use crate::{media, tailnet};

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
use other as os;
#[cfg(windows)]
use windows as os;
#[cfg(windows)]
pub(crate) use windows::encoded_command;

pub struct Options {
    pub check_only: bool,
    pub yes: bool,
    /// Never restart a running background host, which would end its sessions.
    pub keep_host: bool,
    #[cfg(target_os = "linux")]
    pub chrome_user_data_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mark {
    Ready,
    Note,
    /// Something optional is missing.
    Warning,
    /// Something Computer Link needs is missing.
    Problem,
}

/// Prints one result line in the `cl config` format.
pub(crate) fn line(mark: Mark, name: &str, detail: impl Display) {
    let tag = match mark {
        Mark::Ready => " ok ",
        Mark::Note => "    ",
        Mark::Warning => "warn",
        Mark::Problem => "FAIL",
    };
    println!("[{tag}] {name:<18} {detail}");
}

struct Setup {
    check_only: bool,
    yes: bool,
    keep_host: bool,
    interactive: bool,
    problems: Vec<&'static str>,
    warnings: Vec<&'static str>,
}

impl Setup {
    fn new(check_only: bool, yes: bool) -> Self {
        Self {
            check_only,
            yes,
            keep_host: false,
            interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
            problems: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn report(&mut self, mark: Mark, name: &'static str, detail: impl Display) {
        line(mark, name, detail);
        match mark {
            Mark::Problem => self.problems.push(name),
            Mark::Warning => self.warnings.push(name),
            _ => {}
        }
    }

    /// Reports that an item reported as a problem or warning is now ready.
    fn fixed(&mut self, name: &'static str, detail: impl Display) {
        self.problems.retain(|p| *p != name);
        self.warnings.retain(|w| *w != name);
        self.report(Mark::Ready, name, detail);
    }

    fn say(&self, text: impl Display) {
        println!("       {text}");
    }

    /// Whether Computer Link may set up its own per-user files.
    fn may_change(&self) -> bool {
        !self.check_only
    }

    /// Whether `confirm` can get an answer, from the user or `--yes`.
    fn can_ask(&self) -> bool {
        !self.check_only && (self.yes || self.interactive)
    }

    /// Asks before a system change described by `action`.
    fn confirm(&self, question: &str, action: &str) -> bool {
        if !self.can_ask() {
            self.say(format!("To fix: {action}"));
            return false;
        }
        if !self.yes {
            print!("       {question} [Y/n] ");
            let _ = io::stdout().flush();
            let mut answer = String::new();
            if io::stdin().read_line(&mut answer).is_err() {
                return false;
            }
            if !matches!(
                answer.trim().to_ascii_lowercase().as_str(),
                "" | "y" | "yes"
            ) {
                return false;
            }
        }
        self.say(format!("Running: {action}"));
        true
    }

    /// Offers `fix` and runs it after a yes. Returns whether it succeeded.
    fn offer(&self, fix: &Fix) -> bool {
        self.confirm(&fix.question, &fix.shown) && fix.run()
    }
}

/// A system command that fixes a problem.
struct Fix {
    question: String,
    /// The command as the user would type it.
    shown: String,
    program: OsString,
    args: Vec<OsString>,
}

impl Fix {
    fn new(question: impl Into<String>, program: impl Into<OsString>, args: &[&str]) -> Self {
        let program = program.into();
        let shown = std::iter::once(program.to_string_lossy().into_owned())
            .chain(args.iter().map(|arg| {
                if arg.contains(' ') {
                    format!("\"{arg}\"")
                } else {
                    arg.to_string()
                }
            }))
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            question: question.into(),
            shown,
            program,
            args: args.iter().map(OsString::from).collect(),
        }
    }

    /// Runs a shell line, shown as written.
    #[cfg(target_os = "linux")]
    fn shell(question: impl Into<String>, line: &str) -> Self {
        Self {
            question: question.into(),
            shown: line.into(),
            program: "sh".into(),
            args: vec!["-c".into(), line.into()],
        }
    }

    fn run(&self) -> bool {
        match Command::new(&self.program).args(&self.args).status() {
            Ok(status) if status.success() => true,
            Ok(status) => {
                println!("       That command failed ({status}).");
                false
            }
            Err(e) => {
                println!(
                    "       Could not run {}: {e}",
                    self.program.to_string_lossy()
                );
                false
            }
        }
    }
}

pub async fn run(options: Options) -> Result<()> {
    let mut setup = Setup::new(options.check_only, options.yes);
    setup.keep_host = options.keep_host;
    if setup.check_only {
        println!("Checking what Computer Link needs on this computer. Nothing will be changed.\n");
    } else {
        println!("Setting up Computer Link on this computer.\n");
    }
    #[cfg(target_os = "linux")]
    os::session(&mut setup);
    media::init()?;
    gstreamer(&mut setup);
    encoders(&mut setup);
    #[cfg(target_os = "linux")]
    os::kernel(&mut setup);
    tailscale(&mut setup).await;
    lan(&mut setup);
    #[cfg(target_os = "linux")]
    os::finish(&mut setup, options.chrome_user_data_dir).await?;
    #[cfg(windows)]
    os::finish(&mut setup)?;
    #[cfg(windows)]
    os::host(&mut setup).await;
    #[cfg(target_os = "linux")]
    agents(&mut setup, &crate::hosting::binary_path()?);
    #[cfg(not(target_os = "linux"))]
    agents(&mut setup, &std::env::current_exe()?);

    println!();
    if !setup.problems.is_empty() {
        let names = setup.problems.join(", ");
        if setup.check_only {
            bail!("needs attention: {names}. Run `cl config` to set it up");
        }
        bail!("needs attention: {names}. See the steps above");
    }
    if setup.warnings.is_empty() {
        println!("Computer Link is ready.");
    } else {
        println!(
            "Computer Link is ready. Optional: {}. See the notes above.",
            setup.warnings.join(", ")
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub use linux::uninstall;
#[cfg(windows)]
pub use windows::{add_to_path, uninstall};

/// Registers Computer Link's MCP server (`cl mcp`) with Claude Code and Codex. Like
/// the Chrome companion, this changes only per-user files, so it is done
/// without asking.
fn agents(setup: &mut Setup, exe: &Path) {
    use crate::agents::Status;
    for agent in crate::agents::Agent::ALL {
        let name = agent.name();
        let ready = || match agent.location() {
            Ok(file) => format!(
                "can use Computer Link's tools (MCP server `{}` in {})",
                crate::mcp::NAME,
                file.display()
            ),
            Err(_) => "can use Computer Link's tools".to_string(),
        };
        let problem = match agent.status(exe) {
            Ok(Status::NotInstalled) => {
                setup.report(Mark::Note, name, "not installed. Skipped");
                continue;
            }
            Ok(Status::Registered) => {
                setup.report(Mark::Ready, name, ready());
                continue;
            }
            Ok(Status::Taken(command)) => {
                setup.report(
                    Mark::Warning,
                    name,
                    format!(
                        "another MCP server named `{}` runs {command}. Left alone",
                        crate::mcp::NAME
                    ),
                );
                continue;
            }
            Ok(Status::Unregistered) => "Computer Link's MCP server is not registered".to_string(),
            Ok(Status::Outdated(old)) => format!("Computer Link's MCP server runs {old}"),
            Err(e) => {
                setup.report(Mark::Warning, name, format!("{e:#}"));
                continue;
            }
        };
        if !setup.may_change() {
            setup.report(Mark::Warning, name, problem);
            continue;
        }
        match agent.register(exe) {
            Ok(()) => setup.report(Mark::Ready, name, ready()),
            Err(e) => setup.report(
                Mark::Warning,
                name,
                format!("could not register Computer Link's MCP server: {e:#}"),
            ),
        }
    }
}

/// Removes Computer Link's MCP server from Claude Code and Codex, for `cl uninstall`.
#[cfg(any(target_os = "linux", windows))]
fn unregister_agents() {
    for agent in crate::agents::Agent::ALL {
        match agent.unregister() {
            Ok(true) => println!("Removed Computer Link's MCP server from {}.", agent.name()),
            Ok(false) => {}
            Err(e) => println!(
                "Could not remove Computer Link's MCP server from {}: {e:#}",
                agent.name()
            ),
        }
    }
}

fn lan(setup: &mut Setup) {
    const NAME: &str = "LAN addresses";
    let addresses = crate::lan::addresses();
    if addresses.is_empty() {
        setup.report(
            Mark::Note,
            NAME,
            "none. Sessions will stream over Tailscale",
        );
        return;
    }
    let list: Vec<String> = addresses
        .iter()
        .map(|(name, ip, prefix)| format!("{ip}/{prefix} on {name}"))
        .collect();
    setup.report(Mark::Note, NAME, list.join(", "));
}

// ---- GStreamer ----

/// The encoder or decoder to check for when none is installed.
const FALLBACK_ENCODER: &str = "x264enc";
const FALLBACK_DECODER: &str = "avdec_h264";

/// A part of Computer Link and the GStreamer elements it uses.
struct Feature {
    name: &'static str,
    elements: Vec<String>,
    /// Shown when every element is installed.
    ready: String,
}

impl Feature {
    fn missing(&self) -> Vec<String> {
        let mut missing: Vec<String> = Vec::new();
        for element in &self.elements {
            if !media::available(element) && !missing.contains(element) {
                missing.push(element.clone());
            }
        }
        missing
    }
}

fn features() -> Vec<Feature> {
    let encoder = media::encoder_candidates()
        .first()
        .copied()
        .unwrap_or(FALLBACK_ENCODER);
    let decoder = media::decoder_candidates()
        .first()
        .copied()
        .unwrap_or(FALLBACK_DECODER);
    let mut host = media::elements(&media::host_video(encoder, Profile::Work.fps()));
    host.extend(media::elements(&media::host_preview(1920)));
    if let Some(audio) = media::host_audio(Profile::Work) {
        host.extend(media::elements(&audio));
    }
    let mut view = media::elements(&media::client_video(decoder, Profile::Work));
    view.extend(media::elements(&media::client_audio()));
    let video = ["playbin", "appsrc", "appsink", "matroskademux", decoder]
        .map(str::to_string)
        .to_vec();
    vec![
        Feature {
            name: "Desktop hosting",
            elements: host,
            ready: format!("ready, preferred encoder {encoder}"),
        },
        Feature {
            name: "Viewing",
            elements: view,
            ready: format!("ready, preferred decoder {decoder}"),
        },
        Feature {
            name: "Video playback",
            elements: video,
            ready: "ready".into(),
        },
    ]
}

fn gstreamer(setup: &mut Setup) {
    let mut all: Vec<String> = Vec::new();
    for feature in features() {
        let missing = feature.missing();
        if missing.is_empty() {
            setup.report(Mark::Ready, feature.name, &feature.ready);
            continue;
        }
        setup.report(
            Mark::Problem,
            feature.name,
            format!("missing GStreamer elements: {}", missing.join(", ")),
        );
        for element in missing {
            if !all.contains(&element) {
                all.push(element);
            }
        }
    }
    if all.is_empty() {
        return;
    }
    let Some(fix) = os::gstreamer_fix(setup, &all) else {
        return;
    };
    if !setup.offer(&fix) {
        return;
    }
    media::rescan_plugins();
    let mut still_missing = false;
    for feature in features() {
        if !feature.missing().is_empty() {
            still_missing = true;
        } else if setup.problems.contains(&feature.name) {
            setup.fixed(feature.name, &feature.ready);
        }
    }
    if still_missing {
        setup
            .say("Some elements are still missing. Open a new terminal and run `cl config` again.");
    }
}

fn encoders(setup: &mut Setup) {
    let encoders = media::encoder_candidates();
    setup.report(
        Mark::Note,
        "Video encoders",
        media::format_candidates(&encoders),
    );
    let hardware = encoders
        .iter()
        .any(|e| !matches!(*e, "x264enc" | "openh264enc"));
    if !encoders.is_empty() && !hardware {
        setup.say(os::HARDWARE_HINT);
    }
    setup.report(
        Mark::Note,
        "Video decoders",
        media::format_candidates(&media::decoder_candidates()),
    );
}

// ---- Tailscale ----

enum Tailscale {
    Missing,
    /// The Tailscale service isn't answering.
    Stopped(String),
    /// Tailscale runs but isn't connected, with its state.
    SignedOut {
        state: String,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        operator: bool,
    },
    /// Tailscale is connected, but `--shields-up` blocks incoming connections.
    ShieldsUp {
        detail: String,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        operator: bool,
    },
    Ready(String),
}

fn current_user_is_operator(prefs: Option<&tailnet::Prefs>) -> bool {
    let Some(operator) = prefs
        .map(|p| p.operator_user.as_str())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .is_ok_and(|user| user == operator)
}

async fn tailscale_state() -> Tailscale {
    let bin = tailnet::tailscale_bin();
    let installed = if bin.is_absolute() {
        bin.is_file()
    } else {
        find_program(&bin.to_string_lossy()).is_some()
    };
    if !installed {
        return Tailscale::Missing;
    }
    match tailnet::backend_state().await {
        Err(e) => Tailscale::Stopped(format!("{e:#}")),
        Ok(state) if state == "Running" => match tailnet::status().await {
            Ok(status) => {
                let detail = format!(
                    "signed in as {} ({})",
                    status.self_node.short_name(),
                    status
                        .self_node
                        .ipv4()
                        .map(|ip| ip.to_string())
                        .unwrap_or_default()
                );
                let prefs = tailnet::prefs().await.ok();
                if prefs.as_ref().is_some_and(|p| p.shields_up) {
                    Tailscale::ShieldsUp {
                        detail,
                        operator: current_user_is_operator(prefs.as_ref()),
                    }
                } else {
                    Tailscale::Ready(detail)
                }
            }
            Err(e) => Tailscale::SignedOut {
                state: format!("{e:#}"),
                operator: false,
            },
        },
        Ok(state) => {
            let prefs = tailnet::prefs().await.ok();
            Tailscale::SignedOut {
                state,
                operator: current_user_is_operator(prefs.as_ref()),
            }
        }
    }
}

async fn tailscale(setup: &mut Setup) {
    const NAME: &str = "Tailscale";
    let mut reported = false;
    // Installing can be followed by starting the service, signing in, and turning off Shields Up.
    for _ in 0..4 {
        let state = tailscale_state().await;
        let problem = match &state {
            Tailscale::Ready(detail) => {
                if reported {
                    setup.fixed(NAME, detail);
                } else {
                    setup.report(Mark::Ready, NAME, detail);
                }
                setup.say("Sign in to the same Tailscale account on your other computers.");
                return;
            }
            Tailscale::Missing => "not installed".to_string(),
            Tailscale::Stopped(e) => format!("not running: {e}"),
            Tailscale::SignedOut { state, .. } => format!("not connected (state: {state})"),
            Tailscale::ShieldsUp { detail, .. } => {
                format!("{detail}, but blocking incoming connections (--shields-up is on)")
            }
        };
        if reported {
            setup.say(format!("Tailscale is {problem}."));
        } else {
            setup.report(Mark::Problem, NAME, problem);
            reported = true;
        }
        match os::tailscale_fix(setup, &state) {
            Some(fix) if setup.offer(&fix) => {}
            _ => return,
        }
    }
}

// ---- Helpers ----

/// Finds `name` on PATH, as Command::new would.
pub(crate) fn find_program(name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) && Path::new(name).extension().is_none() {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
}

/// A command's standard output, if it ran and succeeded.
fn output(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let out = command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The unpacked Chrome extension, next to the Computer Link program or its build folder.
#[cfg(any(target_os = "linux", windows))]
fn chrome_extension() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(4)
        .map(Path::to_path_buf)
        .chain(std::env::current_dir().ok())
        .map(|dir| dir.join("chrome-extension"))
        .find(|dir| dir.join("manifest.json").is_file())
}

#[cfg(any(target_os = "linux", windows))]
fn chrome_steps(setup: &Setup) {
    match chrome_extension() {
        Some(dir) => {
            setup.say("To add the extension: open chrome://extensions, turn on Developer mode,");
            setup.say(format!("click Load unpacked and select {}", dir.display()));
        }
        None => setup.say(
            "To add the extension: open chrome://extensions, turn on Developer mode, click \
             Load unpacked and select Computer Link's chrome-extension folder.",
        ),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn configure_phone_power(setup: &mut Setup, exe: &std::path::Path) -> Result<()> {
    use crate::{hosting, phone};
    if setup.may_change() {
        hosting::register_power_agent(exe)?;
        #[cfg(target_os = "linux")]
        if crate::gui::display_configured() {
            phone::start(exe)?;
        }
        #[cfg(windows)]
        phone::start(exe)?;
    }
    if let Some(status) =
        phone::read_status().filter(|_| hosting::power_agent_running().unwrap_or(false))
    {
        let (mark, detail) = match status.problem {
            Some(problem) => (Mark::Warning, problem),
            None => (Mark::Ready, format!("ready at {}", status.address)),
        };
        setup.report(mark, "Phone power", detail);
    } else {
        setup.report(
            Mark::Note,
            "Phone power",
            "available independently at sign-in or with cl power-agent",
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::Result;

    use super::{Fix, Mark, Setup, Tailscale, find_program};
    use crate::chrome::Registration;
    use crate::hosting::{self, State};
    use crate::settings::Settings;

    pub const HARDWARE_HINT: &str = "No hardware encoder found. NVIDIA needs the proprietary \
        driver. Intel and AMD need VA-API drivers (intel-media-va-driver or mesa-va-drivers).";

    /// The Debian package that provides a GStreamer element.
    fn debian_packages(element: &str) -> &'static [&'static str] {
        match element {
            "ximagesrc" | "jpegenc" | "matroskademux" | "autoaudiosink" => {
                &["gstreamer1.0-plugins-good"]
            }
            // PulseAudio moved from its own package into plugins-good.
            "pulsesrc" | "pulsesink" => &["gstreamer1.0-plugins-good", "gstreamer1.0-pulseaudio"],
            "glimagesink" => &["gstreamer1.0-gl"],
            "x264enc" => &["gstreamer1.0-plugins-ugly"],
            "avdec_h264" => &["gstreamer1.0-libav"],
            "h264parse" | "openh264enc" | "openh264dec" | "nvh264enc" | "nvautogpuh264enc"
            | "nvh264dec" | "vah264lpenc" | "vah264enc" | "vah264dec" | "qsvh264enc"
            | "qsvh264dec" | "v4l2slh264dec" | "vulkanh264enc" | "vulkanh264dec"
            | "vulkanupload" | "vulkandownload" => &["gstreamer1.0-plugins-bad"],
            "v4l2h264dec" => &["gstreamer1.0-plugins-good"],
            "queue" => &["libgstreamer1.0-0"],
            _ => &["gstreamer1.0-plugins-base"],
        }
    }

    fn apt_install(question: &str, packages: &[&str]) -> Option<Fix> {
        find_program("apt-get")?;
        let available: Vec<&str> = packages
            .iter()
            .copied()
            .filter(|package| {
                Command::new("apt-cache")
                    .args(["show", "--quiet", package])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            })
            .collect();
        if available.is_empty() {
            return None;
        }
        Some(Fix::shell(
            question,
            &format!(
                "sudo apt-get update && sudo apt-get install -y {}",
                available.join(" ")
            ),
        ))
    }

    pub fn gstreamer_fix(setup: &Setup, missing: &[String]) -> Option<Fix> {
        let mut packages: Vec<&str> = Vec::new();
        for element in missing {
            for package in debian_packages(element) {
                if !packages.contains(package) {
                    packages.push(package);
                }
            }
        }
        let fix = apt_install("Install the missing GStreamer plugins now?", &packages);
        if fix.is_none() {
            setup.say(format!(
                "Install the GStreamer plugins that provide {} with your package manager.",
                missing.join(", ")
            ));
        }
        fix
    }

    pub fn tailscale_fix(setup: &Setup, state: &Tailscale) -> Option<Fix> {
        let bin = crate::tailnet::tailscale_bin();
        let bin_str = bin.to_string_lossy();
        let cli_fix = |question: &str, operator: bool, args: &[&str]| {
            if operator {
                Fix::new(question, &bin, args)
            } else {
                let mut sudo_args = Vec::with_capacity(args.len() + 1);
                sudo_args.push(bin_str.as_ref());
                sudo_args.extend_from_slice(args);
                Fix::new(question, "sudo", &sudo_args)
            }
        };
        match state {
            Tailscale::Missing if find_program("curl").is_some() => Some(Fix::shell(
                "Install Tailscale with its official install script?",
                "curl -fsSL https://tailscale.com/install.sh | sh",
            )),
            Tailscale::Missing => {
                setup.say("Install Tailscale from https://tailscale.com/download/linux");
                None
            }
            Tailscale::Stopped(_) if find_program("systemctl").is_some() => Some(Fix::new(
                "Start the Tailscale service?",
                "sudo",
                &["systemctl", "enable", "--now", "tailscaled"],
            )),
            Tailscale::Stopped(_) => {
                setup.say("Start the tailscaled service.");
                None
            }
            Tailscale::SignedOut { state, operator } if state == "NeedsLogin" => Some(cli_fix(
                "Sign in to Tailscale now? It prints a link to open in your browser.",
                *operator,
                &["login"],
            )),
            Tailscale::SignedOut { operator, .. } => {
                Some(cli_fix("Connect Tailscale now?", *operator, &["up"]))
            }
            Tailscale::ShieldsUp { operator, .. } => Some(cli_fix(
                "Allow incoming Tailscale connections?",
                *operator,
                &["set", "--shields-up=false"],
            )),
            Tailscale::Ready(_) => None,
        }
    }

    pub fn session(setup: &mut Setup) {
        const NAME: &str = "Desktop session";
        if hosting::graphical_session() {
            let display = std::env::var("DISPLAY").unwrap_or_default();
            setup.report(Mark::Ready, NAME, format!("X11 ({display})"));
        } else if crate::gui::display_configured() {
            setup.report(
                Mark::Warning,
                NAME,
                "Wayland. Hosting needs an X11 session. Viewing other computers works",
            );
        } else {
            setup.report(
                Mark::Warning,
                NAME,
                "none in this terminal. Run `cl config` from your X11 desktop to start hosting",
            );
        }
    }

    pub fn kernel(setup: &mut Setup) {
        const NAME: &str = "Linux kernel";
        let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        let release = release.trim();
        let mut parts = release
            .split(['.', '-'])
            .map(|part| part.parse::<u32>().ok());
        let version = (parts.next().flatten(), parts.next().flatten());
        match version {
            (Some(major), Some(minor)) if (major, minor) >= (5, 6) => {
                setup.report(Mark::Ready, NAME, release)
            }
            (Some(_), Some(_)) => setup.report(
                Mark::Warning,
                NAME,
                format!("{release}. Shared video folders need Linux 5.6 or newer"),
            ),
            _ => setup.report(Mark::Note, NAME, "unknown version"),
        }
    }

    /// The rest of the setup, after the system checks.
    pub async fn finish(setup: &mut Setup, chrome_user_data_dir: Option<PathBuf>) -> Result<()> {
        let settings = Settings::read()?;
        firewall(setup, settings.port);
        let updated = install(setup).await?;
        host(setup, &settings, updated).await;
        super::configure_phone_power(setup, &hosting::binary_path()?)?;
        chrome(
            setup,
            &Registration::new(chrome_user_data_dir)?,
            &hosting::binary_path()?,
        )?;
        Ok(())
    }

    fn firewall(setup: &mut Setup, port: u16) {
        const NAME: &str = "Firewall";
        let enabled = fs::read_to_string("/etc/ufw/ufw.conf")
            .is_ok_and(|conf| conf.lines().any(|line| line.trim() == "ENABLED=yes"));
        if !enabled {
            setup.report(Mark::Ready, NAME, "ufw is off");
            return;
        }
        // Reading ufw's rules needs root. Don't prompt for a password just to look.
        let rules = super::output("sudo", &["-n", "ufw", "status", "verbose"]);
        for (protocol, label, purpose) in [
            ("udp", "UDP", "Computer Link"),
            ("tcp", "TCP", "Computer Link phone power"),
        ] {
            let allowed = rules.as_ref().is_some_and(|rules| {
                rules.contains(&format!("{port}/{protocol} on tailscale0"))
                    || rules.contains(&format!("{port} on tailscale0"))
            });
            let ready = format!("ufw allows {label} {port} on Tailscale");
            if allowed {
                setup.report(Mark::Ready, NAME, ready);
                continue;
            }
            let (mark, problem) = match rules {
                Some(_) => (
                    Mark::Problem,
                    format!("ufw blocks {label} {port} on Tailscale"),
                ),
                None => (
                    Mark::Warning,
                    format!("ufw is on. Make sure it allows {label} {port} on Tailscale"),
                ),
            };
            setup.report(mark, NAME, problem);
            let fix = Fix::new(
                format!("Allow {label} {port} on Tailscale in ufw?"),
                "sudo",
                &[
                    "ufw",
                    "allow",
                    "in",
                    "on",
                    "tailscale0",
                    "to",
                    "any",
                    "port",
                    &port.to_string(),
                    "proto",
                    protocol,
                    "comment",
                    purpose,
                ],
            );
            if setup.offer(&fix) {
                setup.fixed(NAME, ready);
            }
        }
        lan_firewall(setup, port, rules.as_deref());
    }

    /// A subnet: an IPv4 network address and its prefix length.
    type Net = (std::net::Ipv4Addr, u8);

    /// Checks that ufw lets direct LAN sessions and file transfers reach this
    /// computer's LAN addresses, and offers a rule for each of its subnets
    /// that no rule lets in. `rules` is `ufw status verbose`, when it could be
    /// read without a password.
    fn lan_firewall(setup: &mut Setup, port: u16, rules: Option<&str>) {
        const NAME: &str = "Firewall (LAN)";
        let addresses: Vec<Net> = crate::lan::addresses()
            .into_iter()
            .map(|(_, ip, prefix)| (ip, prefix))
            .collect();
        if addresses.is_empty() {
            setup.report(Mark::Ready, NAME, "no LAN address to allow");
            return;
        }
        let ready = format!("ufw allows UDP {port} from the LAN");
        let Some(rules) = rules else {
            // Without the rules, adding any might widen a narrower policy the
            // user chose, so `--yes` doesn't add them: only an answer does.
            let missing = subnets(&addresses);
            setup.report(
                Mark::Warning,
                NAME,
                format!(
                    "ufw is on. Make sure it allows UDP {port} from {}",
                    missing.join(", ")
                ),
            );
            let fix = lan_fix(&missing, port);
            if setup.yes {
                setup.say(format!(
                    "To fix, if ufw doesn't allow it yet: {}",
                    fix.shown
                ));
            } else if setup.offer(&fix) {
                setup.fixed(NAME, ready);
            }
            return;
        };
        let missing = uncovered_subnets(rules, port, &addresses);
        if missing.is_empty() {
            setup.report(Mark::Ready, NAME, ready);
            return;
        }
        // A warning, not a problem: without the LAN path, sessions still
        // work over Tailscale.
        setup.report(
            Mark::Warning,
            NAME,
            format!(
                "ufw blocks UDP {port} from {}, so direct LAN sessions from there fall back \
                 to Tailscale",
                missing.join(", ")
            ),
        );
        if setup.offer(&lan_fix(&missing, port)) {
            setup.fixed(NAME, ready);
        }
    }

    fn lan_fix(subnets: &[String], port: u16) -> Fix {
        Fix::shell(
            format!("Allow UDP {port} from {} in ufw?", subnets.join(", ")),
            &lan_rule_commands(subnets, port),
        )
    }

    /// The subnets of `addresses`, written `a.b.c.d/n`, without repeats.
    fn subnets(addresses: &[Net]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for &(ip, prefix) in addresses {
            let (net, prefix) = network((ip, prefix));
            let text = format!("{net}/{prefix}");
            if !out.contains(&text) {
                out.push(text);
            }
        }
        out
    }

    /// `net` with the host bits cleared.
    fn network((ip, prefix): Net) -> Net {
        let prefix = prefix.min(32);
        let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
        ((u32::from(ip) & mask).into(), prefix)
    }

    /// Whether one of the two subnets contains the other.
    fn overlap(a: Net, b: Net) -> bool {
        let (a, b) = (network(a), network(b));
        let (wide, narrow) = if a.1 <= b.1 { (a, b) } else { (b, a) };
        network((narrow.0, wide.1)) == wide
    }

    /// The subnets of `addresses` that no IPv4 rule in `ufw status verbose`
    /// output lets UDP `port` in from. Any allow rule whose source overlaps
    /// an address's subnet counts, so a rule the user narrowed to their own
    /// subnet or to one viewer is respected rather than widened.
    fn uncovered_subnets(rules: &str, port: u16, addresses: &[Net]) -> Vec<String> {
        let allows = udp_allows(rules, port);
        let open = rules
            .lines()
            .any(|line| line.trim_start().starts_with("Default: allow (incoming)"));
        let missing: Vec<Net> = addresses
            .iter()
            .copied()
            .filter(|&(ip, prefix)| {
                !open
                    && !allows.iter().any(|allow| {
                        allow.to.is_none_or(|to| overlap(to, (ip, 32)))
                            && overlap(allow.from, (ip, prefix))
                    })
            })
            .collect();
        subnets(&missing)
    }

    /// An IPv4 rule that lets UDP to the port in: from `from`, to `to` (any
    /// address of this computer when unset).
    #[derive(Debug, PartialEq)]
    struct Allow {
        to: Option<Net>,
        from: Net,
    }

    /// The rules in `ufw status [verbose]` output that allow UDP `port` in.
    fn udp_allows(rules: &str, port: u16) -> Vec<Allow> {
        let mut out = Vec::new();
        for line in rules.lines() {
            // Drop the comment ufw prints after `#`.
            let line = line.split('#').next().unwrap_or("");
            if line.contains("(v6)") {
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            // To ALLOW [IN] From, where To is `[address] [ports]`. Rules
            // limited to an interface (`on eth0`) are left out.
            let Some(allow) = words.iter().position(|w| *w == "ALLOW") else {
                continue;
            };
            let to_words = &words[..allow];
            if to_words.is_empty() || to_words.len() > 2 || to_words.contains(&"on") {
                continue;
            }
            let (to, ports) = match to_words {
                [one] => match parse_net(one) {
                    Some(net) => (Some(net), None),
                    None => (None, Some(*one)),
                },
                [address, ports] => match parse_net(address) {
                    Some(net) => (Some(net), Some(*ports)),
                    None => continue,
                },
                _ => continue,
            };
            if ports.is_some_and(|ports| !ports_allow_udp(ports, port)) {
                continue;
            }
            let Some(from) = words[allow + 1..]
                .iter()
                .find(|w| **w != "IN")
                .and_then(|from| parse_net(from))
            else {
                continue;
            };
            out.push(Allow { to, from });
        }
        out
    }

    /// `Anywhere`, an address or a CIDR subnet.
    fn parse_net(text: &str) -> Option<Net> {
        if text == "Anywhere" {
            return Some((std::net::Ipv4Addr::UNSPECIFIED, 0));
        }
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, prefix.parse().ok().filter(|p| *p <= 32)?),
            None => (text, 32),
        };
        Some((address.parse().ok()?, prefix))
    }

    /// Whether ufw's port column (`47820/udp`, `47820`, `47000:48000/udp`,
    /// `22,47820/udp`, `Anywhere/udp`) lets UDP `port` in.
    fn ports_allow_udp(text: &str, port: u16) -> bool {
        let (ports, protocol) = match text.split_once('/') {
            Some((ports, protocol)) => (ports, Some(protocol)),
            None => (text, None),
        };
        if protocol.is_some_and(|p| p != "udp") {
            return false;
        }
        ports == "Anywhere"
            || ports.split(',').any(|part| match part.split_once(':') {
                Some((low, high)) => matches!(
                    (low.parse::<u16>(), high.parse::<u16>()),
                    (Ok(low), Ok(high)) if (low..=high).contains(&port)
                ),
                None => part.parse() == Ok(port),
            })
    }

    /// The shell line that adds an allow rule for each of `subnets`.
    fn lan_rule_commands(subnets: &[String], port: u16) -> String {
        subnets
            .iter()
            .map(|subnet| {
                format!(
                    "sudo ufw allow from {subnet} to any port {port} proto udp \
                     comment 'Computer Link LAN'"
                )
            })
            .collect::<Vec<_>>()
            .join(" && ")
    }

    /// Returns whether the installed copy was replaced.
    async fn install(setup: &mut Setup) -> Result<bool> {
        const NAME: &str = "Install";
        let exe = hosting::binary_path()?;
        let needed = hosting::install_needed()?;
        if needed.is_empty() {
            setup.report(Mark::Ready, NAME, exe.display());
            return Ok(false);
        }
        if !setup.may_change() {
            setup.report(
                Mark::Problem,
                NAME,
                format!("needs to {}", needed.join(", ")),
            );
            return Ok(false);
        }
        hosting::install().await?;
        setup.report(Mark::Ready, NAME, exe.display());
        Ok(needed.contains(&"update the installed copy"))
    }

    async fn host(setup: &mut Setup, settings: &Settings, updated: bool) {
        const NAME: &str = "Background host";
        let state = match hosting::status().await {
            Ok(state) => state,
            Err(e) => {
                setup.report(Mark::Warning, NAME, format!("{e:#}"));
                return;
            }
        };
        match &state {
            State::Ready(address) => setup.report(Mark::Ready, NAME, format!("ready at {address}")),
            State::Busy(who) => setup.report(Mark::Ready, NAME, format!("in a session with {who}")),
            State::Starting => setup.report(Mark::Note, NAME, "starting"),
            State::Waiting(why) => setup.report(Mark::Warning, NAME, format!("waiting: {why}")),
            State::Blocked(why) => setup.report(Mark::Problem, NAME, why),
            State::Stopped if !settings.autostart => setup.report(
                Mark::Note,
                NAME,
                "off. Turn on Host at sign-in in the launcher to host this computer",
            ),
            State::Stopped if hosting::graphical_session() => setup.report(
                Mark::Note,
                NAME,
                "stopped for this login. Click Start hosting in the launcher",
            ),
            State::Stopped => setup.report(
                Mark::Note,
                NAME,
                "starts when you sign in to an X11 desktop",
            ),
        }
        if !(updated && state.active()) {
            return;
        }
        setup.say(
            "It is still running the previous version of Computer Link, and restarts on the new one by \
             itself once nobody is connected.",
        );
        if setup.keep_host || !setup.can_ask() {
            return;
        }
        if setup.confirm(
            "Restart it now? Incoming sessions will end.",
            "restart the background host",
        ) {
            match async {
                hosting::stop().await?;
                hosting::start().await
            }
            .await
            {
                Ok(()) => setup.say("Restarted the background host."),
                Err(e) => setup.say(format!("Could not restart the background host: {e:#}")),
            }
        }
    }

    fn chrome(setup: &mut Setup, registration: &Registration, exe: &Path) -> Result<()> {
        const NAME: &str = "Chrome companion";
        if !registration.chrome_found() {
            setup.report(Mark::Note, NAME, "Chrome not found. Skipped");
            return Ok(());
        }
        if registration.points_to(exe) {
            setup.report(Mark::Ready, NAME, registration.location());
            return Ok(());
        }
        if !setup.may_change() {
            setup.report(Mark::Warning, NAME, "not registered with Chrome");
            return Ok(());
        }
        registration.install(exe)?;
        setup.report(Mark::Ready, NAME, registration.location());
        super::chrome_steps(setup);
        Ok(())
    }

    pub async fn uninstall(chrome_user_data_dir: Option<PathBuf>) -> Result<()> {
        hosting::uninstall().await?;
        println!("Removed Computer Link's installed copy, terminal command and startup entry.");
        let registration = Registration::new(chrome_user_data_dir)?;
        registration.uninstall()?;
        println!("Removed the Chrome companion. Remove the extension in chrome://extensions.");
        super::unregister_agents();
        println!("Your preferences and shared folders are kept.");
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const STATUS: &str = "Status: active
Logging: on (low)
Default: deny (incoming), allow (outgoing), disabled (routed)
New profiles: skip

To                         Action      From
--                         ------      ----
47820/udp on tailscale0    ALLOW IN    Anywhere                   # Computer Link
47820/tcp on tailscale0    ALLOW IN    Anywhere                   # Computer Link phone power
22/tcp                     ALLOW IN    172.16.0.0/12
47820/udp (v6) on tailscale0 ALLOW IN  Anywhere (v6)
";

        fn net(text: &str) -> Net {
            parse_net(text).unwrap()
        }

        fn missing(rules: &str, addresses: &[&str]) -> Vec<String> {
            let addresses: Vec<Net> = addresses.iter().map(|a| net(a)).collect();
            uncovered_subnets(rules, 47820, &addresses)
        }

        fn with(rule: &str) -> String {
            format!("{STATUS}{rule}\n")
        }

        #[test]
        fn an_uncovered_address_offers_its_own_subnet() {
            // Rules on tailscale0, for TCP, other ports and IPv6 don't count.
            assert_eq!(
                missing(STATUS, &["192.168.1.20/24", "169.254.13.203/16"]),
                ["192.168.1.0/24", "169.254.0.0/16"]
            );
            assert_eq!(
                missing(
                    &with("47821/udp ALLOW IN 192.168.1.0/24"),
                    &["192.168.1.20/24"]
                ),
                ["192.168.1.0/24"]
            );
            assert_eq!(
                missing(&with("47820/tcp ALLOW IN Anywhere"), &["192.168.1.20/24"]),
                ["192.168.1.0/24"]
            );
        }

        #[test]
        fn a_subnet_rule_covers_the_addresses_inside_it() {
            for rule in [
                // README's own example, and the broad range.
                "47820/udp ALLOW IN 192.168.1.0/24",
                "47820/udp ALLOW IN 192.168.0.0/16",
                // One viewer: a narrow choice to respect, not to widen.
                "47820/udp ALLOW IN 192.168.1.5",
                // Only to this computer's address.
                "192.168.1.20 47820/udp ALLOW IN 192.168.1.0/24",
            ] {
                let rules = with(rule);
                assert!(missing(&rules, &["192.168.1.20/24"]).is_empty(), "{rule}");
                // A subnet the rule doesn't reach is still reported.
                assert_eq!(
                    missing(&rules, &["192.168.1.20/24", "10.1.0.4/16"]),
                    ["10.1.0.0/16"],
                    "{rule}"
                );
            }
            let anywhere = with("47820/udp ALLOW IN Anywhere");
            assert!(missing(&anywhere, &["192.168.1.20/24", "10.1.0.4/16"]).is_empty());
            let elsewhere = with("192.168.1.99 47820/udp ALLOW IN 192.168.1.0/24");
            assert_eq!(
                missing(&elsewhere, &["192.168.1.20/24"]),
                ["192.168.1.0/24"]
            );
        }

        #[test]
        fn port_less_and_port_range_rules_count() {
            for rule in [
                "Anywhere ALLOW IN 192.168.1.0/24",
                "Anywhere/udp ALLOW IN 192.168.1.0/24",
                "47820 ALLOW IN 192.168.1.0/24",
                "47000:48000/udp ALLOW IN 192.168.1.0/24",
                "22,47820/udp ALLOW IN 192.168.1.0/24",
            ] {
                assert!(
                    missing(&with(rule), &["192.168.1.20/24"]).is_empty(),
                    "{rule}"
                );
            }
            for rule in [
                "Anywhere/tcp ALLOW IN 192.168.1.0/24",
                "47821:48000/udp ALLOW IN 192.168.1.0/24",
                "Anywhere on eth0 ALLOW IN 192.168.1.0/24",
            ] {
                assert_eq!(
                    missing(&with(rule), &["192.168.1.20/24"]),
                    ["192.168.1.0/24"],
                    "{rule}"
                );
            }
        }

        #[test]
        fn a_default_allow_policy_covers_everything() {
            let open = STATUS.replace("Default: deny (incoming)", "Default: allow (incoming)");
            assert!(missing(&open, &["192.168.1.20/24"]).is_empty());
        }

        #[test]
        fn subnets_overlap_either_way() {
            assert!(overlap(net("192.168.1.0/24"), net("192.168.0.0/16")));
            assert!(overlap(net("192.168.0.0/16"), net("192.168.1.5")));
            assert!(!overlap(net("192.168.1.0/24"), net("192.168.2.0/24")));
            assert!(overlap(net("Anywhere"), net("10.1.2.3/8")));
        }

        #[test]
        fn offers_one_rule_per_missing_subnet() {
            let subnets = ["192.168.1.0/24".to_string(), "169.254.0.0/16".to_string()];
            assert_eq!(
                lan_rule_commands(&subnets, 47820),
                "sudo ufw allow from 192.168.1.0/24 to any port 47820 proto udp \
                 comment 'Computer Link LAN' && sudo ufw allow from 169.254.0.0/16 to any \
                 port 47820 proto udp comment 'Computer Link LAN'"
            );
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::path::{Path, PathBuf};

    use anyhow::Result;
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

    use super::{Fix, Mark, Setup, Tailscale, find_program};
    use crate::chrome::Registration;
    use crate::settings::Settings;

    pub const HARDWARE_HINT: &str =
        "No hardware encoder found. Update your graphics driver to use the GPU encoder.";
    const RULE: &str = "Computer Link";
    const PHONE_RULE: &str = "Computer Link phone app";
    const SYSTEM_ENVIRONMENT: &str =
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

    fn winget(question: &str, id: &str) -> Option<Fix> {
        let winget = find_program("winget")?;
        Some(Fix::new(
            question,
            winget,
            &[
                "install",
                "--exact",
                "--id",
                id,
                "--accept-package-agreements",
                "--accept-source-agreements",
            ],
        ))
    }

    pub fn gstreamer_fix(setup: &Setup, missing: &[String]) -> Option<Fix> {
        let fix = winget(
            "Install the full GStreamer runtime now?",
            "gstreamerproject.gstreamer",
        );
        if fix.is_none() {
            setup.say(format!(
                "Install the full 64-bit MSVC GStreamer runtime. It provides {}.",
                missing.join(", ")
            ));
        }
        fix
    }

    pub fn tailscale_fix(setup: &Setup, state: &Tailscale) -> Option<Fix> {
        match state {
            Tailscale::Missing => {
                let fix = winget("Install Tailscale now?", "Tailscale.Tailscale");
                if fix.is_none() {
                    setup.say("Install Tailscale from https://tailscale.com/download/windows");
                }
                fix
            }
            Tailscale::Stopped(_) => {
                setup.say("Open Tailscale from the Start menu.");
                None
            }
            Tailscale::SignedOut { state, .. } if state == "NeedsLogin" => Some(Fix::new(
                "Sign in to Tailscale now? It opens your browser.",
                crate::tailnet::tailscale_bin(),
                &["up"],
            )),
            Tailscale::SignedOut { .. } => Some(Fix::new(
                "Connect Tailscale now?",
                crate::tailnet::tailscale_bin(),
                &["up"],
            )),
            Tailscale::ShieldsUp { .. } => Some(Fix::new(
                "Allow incoming Tailscale connections?",
                crate::tailnet::tailscale_bin(),
                &["set", "--shields-up=false"],
            )),
            Tailscale::Ready(_) => None,
        }
    }

    pub fn finish(setup: &mut Setup) -> Result<()> {
        let exe = std::env::current_exe()?;
        program_path(setup, &exe)?;
        gstreamer_path(setup)?;
        firewall(setup, Settings::read()?.port, &exe);
        super::configure_phone_power(setup, &exe)?;
        chrome(setup, &Registration::new()?, &exe)?;
        Ok(())
    }

    /// Registers hosting at sign-in (shown in Task Manager's Startup apps)
    /// and reports the background host.
    pub async fn host(setup: &mut Setup) {
        use crate::hosting::{self, State};
        const NAME: &str = "Background host";
        let settings = match Settings::read() {
            Ok(settings) => settings,
            Err(e) => return setup.report(Mark::Warning, NAME, format!("{e:#}")),
        };
        let mut registered = false;
        if setup.may_change() {
            match hosting::ensure_registered(&settings) {
                Ok(changed) => registered = changed,
                Err(e) => {
                    return setup.report(
                        Mark::Problem,
                        NAME,
                        format!("could not register startup: {e:#}"),
                    );
                }
            }
        }
        let startup = hosting::startup_status(&settings).unwrap_or("unknown");
        let mut state = hosting::status().await.unwrap_or_default();
        if registered && startup == "Enabled" && !state.active() {
            match hosting::start().await {
                Ok(()) => state = hosting::status().await.unwrap_or_default(),
                Err(e) => setup.say(format!("Could not start the background host: {e:#}")),
            }
        }
        match &state {
            State::Ready(address) => setup.report(Mark::Ready, NAME, format!("ready at {address}")),
            State::Busy(who) => setup.report(Mark::Ready, NAME, format!("in a session with {who}")),
            State::Starting => setup.report(Mark::Note, NAME, "starting"),
            State::Waiting(why) => setup.report(Mark::Warning, NAME, format!("waiting: {why}")),
            State::Blocked(why) => setup.report(Mark::Problem, NAME, why),
            State::Stopped if startup == "Off" => setup.report(
                Mark::Note,
                NAME,
                "off. Turn on Host at sign-in in the launcher to host this computer",
            ),
            State::Stopped if startup == "Enabled" => setup.report(
                Mark::Note,
                NAME,
                "stopped for this sign-in. Click Start hosting in the launcher",
            ),
            State::Stopped => setup.report(Mark::Warning, NAME, startup),
        }
    }

    fn normalize(dir: &str) -> String {
        dir.trim().trim_end_matches(['\\', '/']).to_lowercase()
    }

    /// Expands `%NAME%` references in a registry Path.
    fn expand(value: &str) -> String {
        let mut out = String::new();
        let mut rest = value;
        while let Some(start) = rest.find('%') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            match after.find('%') {
                Some(end) => {
                    let name = &after[..end];
                    match std::env::var(name) {
                        Ok(v) => out.push_str(&v),
                        Err(_) => out.push_str(&format!("%{name}%")),
                    }
                    rest = &after[end + 1..];
                }
                None => {
                    out.push_str(&rest[start..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        out
    }

    fn user_path() -> String {
        CURRENT_USER
            .open("Environment")
            .and_then(|key| key.get_string("Path"))
            .unwrap_or_default()
    }

    /// The folders on the Path that new programs, such as Chrome, start with.
    fn saved_path() -> Vec<String> {
        let system = LOCAL_MACHINE
            .open(SYSTEM_ENVIRONMENT)
            .and_then(|key| key.get_string("Path"))
            .unwrap_or_default();
        [system, user_path()]
            .iter()
            .flat_map(|path| {
                path.split(';')
                    .map(|dir| normalize(&expand(dir)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The folder this process loaded GStreamer from, unless it is Computer Link's own folder.
    fn gstreamer_dir() -> Option<PathBuf> {
        let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        if exe_dir.join("gstreamer-1.0-0.dll").is_file() {
            return None;
        }
        std::env::split_paths(&std::env::var_os("PATH")?)
            .find(|dir| dir.join("gstreamer-1.0-0.dll").is_file())
    }

    fn gstreamer_path(setup: &mut Setup) -> Result<()> {
        const NAME: &str = "GStreamer on Path";
        match gstreamer_dir() {
            Some(dir) => on_path(
                setup,
                NAME,
                &dir,
                "so Chrome and shortcuts can't start Computer Link",
                "Reopen Chrome to use it",
            ),
            None => {
                setup.report(Mark::Ready, NAME, "found next to computer-link.exe");
                Ok(())
            }
        }
    }

    /// Writes `cl.cmd` next to the program and puts that folder on the Path
    /// so `cl` works in a new terminal.
    fn program_path(setup: &mut Setup, exe: &Path) -> Result<()> {
        let Some(dir) = exe.parent() else {
            return Ok(());
        };
        if setup.may_change()
            && let Err(e) = crate::terminal::write_shim(exe)
        {
            setup.report(Mark::Problem, "cl command", format!("{e:#}"));
        }
        on_path(
            setup,
            "cl on Path",
            dir,
            "so `cl` doesn't work in a terminal",
            "Open a new terminal to run `cl`",
        )
    }

    /// Checks that `dir` is on the saved Path, and offers to add it to the
    /// user Path.
    fn on_path(
        setup: &mut Setup,
        name: &'static str,
        dir: &Path,
        why: &str,
        after: &str,
    ) -> Result<()> {
        let shown = dir.display().to_string();
        if saved_path().contains(&normalize(&shown)) {
            setup.report(Mark::Ready, name, &shown);
            return Ok(());
        }
        setup.report(
            Mark::Problem,
            name,
            format!("{shown} is not on your Windows Path, {why}"),
        );
        if setup.confirm(
            "Add it to your Windows Path?",
            &format!("add {shown} to your user Path"),
        ) {
            append_user_path(&shown)?;
            setup.fixed(name, format!("{shown}. {after}"));
        }
        Ok(())
    }

    /// Adds `dir` to the user Path unless the saved Path already has it.
    /// Returns whether it was added. Used when the launcher opens.
    pub fn add_to_path(dir: &Path) -> Result<bool> {
        let shown = dir.display().to_string();
        if saved_path().contains(&normalize(&shown)) {
            return Ok(false);
        }
        append_user_path(&shown)?;
        Ok(true)
    }

    fn append_user_path(dir: &str) -> Result<()> {
        let current = user_path();
        let updated = if current.trim().is_empty() {
            dir.to_string()
        } else {
            format!("{};{dir}", current.trim_end_matches(';'))
        };
        CURRENT_USER
            .create("Environment")
            .and_then(|key| key.set_expand_string("Path", &updated))?;
        broadcast_environment_change();
        Ok(())
    }

    /// Tells Explorer and other programs to reload the Path.
    fn broadcast_environment_change() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SendMessageTimeoutW(
                window: isize,
                message: u32,
                wparam: usize,
                lparam: isize,
                flags: u32,
                timeout: u32,
                result: *mut usize,
            ) -> isize;
        }
        const HWND_BROADCAST: isize = 0xffff;
        const WM_SETTINGCHANGE: u32 = 0x001a;
        const SMTO_ABORTIFHUNG: u32 = 0x0002;
        let name: Vec<u16> = "Environment\0".encode_utf16().collect();
        let mut result = 0;
        // SAFETY: `name` is NUL-terminated and outlives the call.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                name.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                5000,
                &mut result,
            );
        }
    }

    fn rule_matches(port: u16, exe: &Path) -> bool {
        show_rule(RULE).is_some_and(|rule| {
            rule.contains(&exe.display().to_string().to_lowercase())
                && rule.contains(&port.to_string())
                && rule.contains("localsubnet")
        })
    }

    fn show_rule(name: &str) -> Option<String> {
        super::output(
            "netsh",
            &[
                "advfirewall",
                "firewall",
                "show",
                "rule",
                &format!("name={name}"),
                "verbose",
            ],
        )
        .map(|rule| rule.to_lowercase())
    }

    /// Encodes a script for `powershell -EncodedCommand`.
    pub(crate) fn encoded_command(script: &str) -> String {
        base64(
            &script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>(),
        )
    }

    /// Runs `line` in an elevated Command Prompt after Windows asks for permission.
    fn elevated(question: &str, shown: &str, line: &str) -> Fix {
        let script = format!(
            "$p = Start-Process -FilePath cmd.exe -Verb RunAs -Wait -PassThru -ArgumentList '/c', '{}'; exit $p.ExitCode",
            line.replace('\'', "''")
        );
        let encoded = encoded_command(&script);
        let mut fix = Fix::new(
            question,
            "powershell",
            &["-NoProfile", "-EncodedCommand", &encoded],
        );
        fix.shown = shown.into();
        fix
    }

    fn firewall(setup: &mut Setup, port: u16, exe: &Path) {
        const NAME: &str = "Firewall";
        let phone_rule = show_rule(PHONE_RULE).is_some_and(|rule| {
            rule.contains(&exe.display().to_string().to_lowercase())
                && rule.contains(&port.to_string())
                && rule.contains("tcp")
                && rule.contains("100.64.0.0/")
        });
        let exe_path = exe.display();
        for (present, name, protocol, sources) in [
            (
                rule_matches(port, exe),
                RULE,
                "UDP",
                "100.64.0.0/10,fd7a:115c:a1e0::/48,169.254.0.0/16,LocalSubnet",
            ),
            (phone_rule, PHONE_RULE, "TCP", "100.64.0.0/10"),
        ] {
            let ready = format!("allows {protocol} {port} for {name}");
            if present {
                setup.report(Mark::Ready, NAME, &ready);
                continue;
            }
            setup.report(
                Mark::Problem,
                NAME,
                format!("no Windows Firewall rule allows {protocol} {port} for {name}"),
            );
            let fix = elevated(
                "Add the firewall rule? Windows will ask for administrator permission.",
                &format!("allow inbound {protocol} {port} for {exe_path} as an administrator"),
                &format!(
                    "netsh advfirewall firewall delete rule name=\"{name}\" >nul & \
                     netsh advfirewall firewall add rule name=\"{name}\" dir=in action=allow \
                     program=\"{exe_path}\" protocol={protocol} localport={port} \
                     remoteip={sources} profile=any"
                ),
            );
            if setup.offer(&fix) {
                setup.fixed(NAME, ready);
            }
        }
    }

    fn chrome(setup: &mut Setup, registration: &Registration, exe: &Path) -> Result<()> {
        const NAME: &str = "Chrome companion";
        if !registration.chrome_found() {
            setup.report(Mark::Note, NAME, "Chrome not found. Skipped");
            return Ok(());
        }
        if registration.points_to(exe) {
            setup.report(Mark::Ready, NAME, registration.location());
            return Ok(());
        }
        if !setup.may_change() {
            setup.report(Mark::Warning, NAME, "not registered with Chrome");
            return Ok(());
        }
        registration.install(exe)?;
        setup.report(Mark::Ready, NAME, registration.location());
        super::chrome_steps(setup);
        if setup.interactive {
            let _ = std::process::Command::new("cmd")
                .args(["/c", "start", "", "chrome.exe", "chrome://extensions"])
                .status();
        }
        Ok(())
    }

    pub fn uninstall(yes: bool) -> Result<()> {
        tokio::runtime::Runtime::new()?.block_on(crate::hosting::uninstall())?;
        println!("Stopped hosting and removed Computer Link from Task Manager's Startup apps.");
        Registration::new()?.uninstall()?;
        println!("Removed the Chrome companion. Remove the extension in chrome://extensions.");
        super::unregister_agents();
        let port = Settings::read()?.port;
        let exe = crate::hosting::binary_path()?;
        if rule_matches(port, &exe) || show_rule(PHONE_RULE).is_some() {
            let setup = Setup::new(false, yes);
            let line = [RULE, PHONE_RULE]
                .map(|rule| format!("netsh advfirewall firewall delete rule name=\"{rule}\""))
                .join(" & ");
            let fix = elevated(
                "Remove Computer Link's firewall rules? Windows will ask for administrator \
                 permission.",
                "remove the Computer Link firewall rules as an administrator",
                &line,
            );
            if setup.offer(&fix) {
                println!("Removed the firewall rules.");
            }
        }
        Ok(())
    }

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn base64_matches_known_values() {
            assert_eq!(super::base64(b"Man"), "TWFu");
            assert_eq!(super::base64(b"Ma"), "TWE=");
            assert_eq!(super::base64(b"M"), "TQ==");
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::Path;

    use super::{Fix, Setup, Tailscale};

    pub const HARDWARE_HINT: &str = "No hardware encoder found.";

    pub fn gstreamer_fix(setup: &Setup, missing: &[String]) -> Option<Fix> {
        setup.say(format!(
            "Install the GStreamer plugins that provide {}.",
            missing.join(", ")
        ));
        None
    }

    pub fn tailscale_fix(setup: &Setup, state: &Tailscale) -> Option<Fix> {
        match state {
            Tailscale::Missing => {
                setup.say("Install Tailscale from https://tailscale.com/download/mac");
                None
            }
            Tailscale::Stopped(_) => {
                if Path::new("/Applications/Tailscale.app").exists() {
                    Some(Fix::new("Open Tailscale?", "open", &["-a", "Tailscale"]))
                } else {
                    setup.say("Open Tailscale from Applications.");
                    None
                }
            }
            Tailscale::SignedOut { state, .. } if state == "NeedsLogin" => Some(Fix::new(
                "Sign in to Tailscale now? It opens your browser.",
                crate::tailnet::tailscale_bin(),
                &["login"],
            )),
            Tailscale::SignedOut { .. } => Some(Fix::new(
                "Connect Tailscale now?",
                crate::tailnet::tailscale_bin(),
                &["up"],
            )),
            Tailscale::ShieldsUp { .. } => Some(Fix::new(
                "Allow incoming Tailscale connections?",
                crate::tailnet::tailscale_bin(),
                &["set", "--shields-up=false"],
            )),
            Tailscale::Ready(_) => None,
        }
    }
}

/// Other Unix systems: checks only, with hints.
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod other {
    use super::{Fix, Setup, Tailscale};

    pub const HARDWARE_HINT: &str = "No hardware encoder found.";

    pub fn gstreamer_fix(setup: &Setup, missing: &[String]) -> Option<Fix> {
        setup.say(format!(
            "Install the GStreamer plugins that provide {}.",
            missing.join(", ")
        ));
        None
    }

    pub fn tailscale_fix(setup: &Setup, state: &Tailscale) -> Option<Fix> {
        match state {
            Tailscale::ShieldsUp { .. } => {
                setup.say("Run `tailscale set --shields-up=false` to allow incoming connections.");
            }
            _ => setup.say("Install Tailscale and sign in from its menu."),
        }
        None
    }
}
