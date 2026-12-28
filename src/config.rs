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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        let mut command = Command::new(&self.program);
        #[cfg(target_os = "macos")]
        command.env("TAILSCALE_BE_CLI", "1");
        match command.args(&self.args).status() {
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
    #[cfg(target_os = "macos")]
    os::permissions(&mut setup);
    media::init()?;
    gstreamer(&mut setup);
    encoders(&mut setup);
    #[cfg(target_os = "macos")]
    os::audio(&mut setup);
    #[cfg(target_os = "linux")]
    os::kernel(&mut setup);
    os::controllers(&mut setup);
    #[cfg(windows)]
    os::microphone(&mut setup);
    #[cfg(any(target_os = "linux", windows))]
    os::fans(&mut setup);
    tailscale(&mut setup).await;
    lan(&mut setup);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    os::finish(&mut setup, options.chrome_user_data_dir).await?;
    #[cfg(windows)]
    os::finish(&mut setup)?;
    #[cfg(windows)]
    os::host(&mut setup).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    agents(&mut setup, &crate::hosting::binary_path()?);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
#[cfg(target_os = "macos")]
pub use macos::uninstall;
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
        if !setup.may_change() || agent.is_externally_managed() {
            let note = if agent.is_externally_managed() {
                format!("{problem}. Update `{}` in {}", crate::mcp::NAME, name)
            } else {
                problem
            };
            setup.report(Mark::Warning, name, note);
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
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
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
    let names: Vec<&str> = addresses.iter().map(|(n, _, _)| n.as_str()).collect();
    let media = crate::traffic::classify_interfaces(&names);
    let list: Vec<String> = addresses
        .iter()
        .map(|(name, ip, prefix)| match media.get(name).copied() {
            Some((Some(crate::traffic::Medium::Ethernet), false)) => {
                format!("{ip}/{prefix} on {name} (Ethernet)")
            }
            Some((Some(crate::traffic::Medium::WiFi), false)) => {
                format!("{ip}/{prefix} on {name} (Wi-Fi)")
            }
            Some((_, true)) => format!("{ip}/{prefix} on {name} (virtual)"),
            _ => format!("{ip}/{prefix} on {name}"),
        })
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
    match tailnet::snapshot().await {
        Err(e) => Tailscale::Stopped(format!("{e:#}")),
        Ok(snap) if snap.backend_state == "Running" => {
            let detail = format!(
                "signed in as {} ({})",
                snap.self_node.short_name(),
                snap.self_node
                    .ipv4()
                    .map(|ip| ip.to_string())
                    .unwrap_or_default()
            );
            if snap.prefs.as_ref().is_some_and(|p| p.shields_up) {
                Tailscale::ShieldsUp {
                    detail,
                    operator: current_user_is_operator(snap.prefs.as_ref()),
                }
            } else {
                Tailscale::Ready(detail)
            }
        }
        Ok(snap) => Tailscale::SignedOut {
            state: snap.backend_state,
            operator: current_user_is_operator(snap.prefs.as_ref()),
        },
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
#[cfg_attr(target_os = "macos", allow(dead_code))]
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
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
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

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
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

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn configure_phone_power(setup: &mut Setup, exe: &std::path::Path) -> Result<()> {
    use crate::{hosting, phone};
    if setup.may_change() {
        let _ = crate::settings::Settings::update(|settings| {
            settings.power_agent = true;
            Ok(())
        });
        hosting::register_power_agent(exe)?;
        #[cfg(target_os = "linux")]
        if crate::gui::display_configured() {
            phone::start(exe)?;
        }
        #[cfg(any(windows, target_os = "macos"))]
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
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::Result;

    use super::{Fix, Mark, Setup, Tailscale, find_program};
    use crate::chrome::Registration;
    use crate::hosting;
    use crate::settings::Settings;

    pub const HARDWARE_HINT: &str = "No hardware encoder found. NVIDIA needs the proprietary \
        driver. Intel and AMD need VA-API drivers (intel-media-va-driver or mesa-va-drivers).";

    /// The Debian package that provides a GStreamer element.
    fn debian_packages(element: &str) -> &'static [&'static str] {
        match element {
            "ximagesrc" | "autoaudiosink" => &["gstreamer1.0-plugins-good"],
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

    pub fn controllers(setup: &mut Setup) {
        use crate::gamepad::linux::{UinputStatus, uinput_status};
        const NAME: &str = "Game controllers";
        match uinput_status() {
            UinputStatus::Ready => {
                setup.report(Mark::Ready, NAME, "/dev/uinput ready");
            }
            status => {
                let detail = match status {
                    UinputStatus::Missing => {
                        "/dev/uinput not present. Viewing works; hosting controllers in Game mode needs the uinput module"
                    }
                    UinputStatus::PermissionDenied => {
                        "no write access to /dev/uinput. Viewing works; hosting controllers in Game mode needs a udev rule"
                    }
                    UinputStatus::Unavailable | UinputStatus::Ready => {
                        "/dev/uinput unavailable. Viewing works; hosting controllers in Game mode needs uinput access"
                    }
                };
                setup.report(Mark::Warning, NAME, detail);
                let fix = Fix::shell(
                    "Enable /dev/uinput access for virtual game controllers?",
                    "sudo sh -c 'printf \"%s\\n\" \"uinput\" > /etc/modules-load.d/computer-link-uinput.conf && \
                     printf \"%s\\n\" \"KERNEL==\\\"uinput\\\", SUBSYSTEM==\\\"misc\\\", OPTIONS+=\\\"static_node=uinput\\\", TAG+=\\\"uaccess\\\"\" > /etc/udev/rules.d/60-computer-link-uinput.rules' && \
                     sudo modprobe uinput && sudo udevadm control --reload-rules && sudo udevadm trigger --name-match=uinput",
                );
                if setup.offer(&fix) && uinput_status() == UinputStatus::Ready {
                    setup.fixed(NAME, "/dev/uinput ready");
                }
            }
        }
    }

    enum BoardHwmonStatus {
        NoneLoaded,
        ReadOnlyDriver { count: usize, chip: String },
        NeedsUdev { count: usize },
        Ready { count: usize },
    }

    pub fn fans(setup: &mut Setup) {
        const NAME: &str = "Motherboard fans";
        match board_hwmon_status() {
            BoardHwmonStatus::Ready { count } => {
                setup.report(
                    Mark::Ready,
                    NAME,
                    format!("{count} CPU/case fan sensor(s) ready"),
                );
            }
            BoardHwmonStatus::NeedsUdev { count } => {
                setup.report(
                    Mark::Warning,
                    NAME,
                    format!(
                        "{count} fan(s) found, but PWM control needs write access via a udev rule"
                    ),
                );
                let fix = Fix::new(
                    "Grant this user write access to motherboard fan PWM controls?",
                    "sudo",
                    &[
                        "sh",
                        "-c",
                        include_str!("../scripts/setup-hwmon.sh"),
                        "computer-link-hwmon",
                        "permissions",
                    ],
                );
                if setup.offer(&fix)
                    && let BoardHwmonStatus::Ready { count } = board_hwmon_status()
                {
                    setup.fixed(NAME, format!("{count} CPU/case fan sensor(s) ready"));
                }
            }
            BoardHwmonStatus::ReadOnlyDriver { count, chip } => {
                report_readonly_board_fans(setup, NAME, count, &chip);
            }
            BoardHwmonStatus::NoneLoaded => {
                setup.report(
                    Mark::Warning,
                    NAME,
                    "no motherboard hwmon driver loaded (CPU and case fans not exposed yet)",
                );
                let fix = Fix::new(
                    "Load the motherboard Super I/O hwmon driver and enable CPU/case fan control?",
                    "sudo",
                    &[
                        "sh",
                        "-c",
                        include_str!("../scripts/setup-hwmon.sh"),
                        "computer-link-hwmon",
                        "load",
                    ],
                );
                if setup.offer(&fix) {
                    match board_hwmon_status() {
                        BoardHwmonStatus::Ready { count } => {
                            setup.fixed(NAME, format!("{count} CPU/case fan sensor(s) ready"));
                        }
                        BoardHwmonStatus::ReadOnlyDriver { count, chip } => {
                            report_readonly_board_fans(setup, NAME, count, &chip);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn report_readonly_board_fans(setup: &mut Setup, name: &'static str, count: usize, chip: &str) {
        let lower = chip.to_ascii_lowercase();
        let secure_boot = secure_boot_enabled();
        if lower.starts_with("nct668") {
            let sb_note = if secure_boot {
                " (Secure Boot is on: signing/enrolling a MOK key via DKMS or disabling Secure Boot is required to load the out-of-tree module)"
            } else {
                ""
            };
            setup.report(
                Mark::Warning,
                name,
                format!(
                    "{count} fan(s) readable via {chip}, but Linux's in-tree nct6683 driver exposes read-only PWM; install Fred78290/nct6687d for writable CPU/case fan control{sb_note}"
                ),
            );
            let fix = Fix::new(
                "Install the pinned nct6687d DKMS driver, replacing any existing nct6687d/1 build?",
                "sudo",
                &[
                    "sh",
                    "-c",
                    include_str!("../scripts/setup-hwmon.sh"),
                    "computer-link-hwmon",
                    "install",
                ],
            );
            if setup.offer(&fix)
                && let BoardHwmonStatus::Ready { count } = board_hwmon_status()
            {
                setup.fixed(name, format!("{count} CPU/case fan sensor(s) ready"));
            }
        } else {
            setup.report(
                Mark::Warning,
                name,
                format!(
                    "{count} fan(s) readable via {chip}, but the loaded hwmon driver exposes read-only PWM"
                ),
            );
        }
    }

    fn secure_boot_enabled() -> bool {
        super::output("mokutil", &["--sb-state"])
            .is_some_and(|out| out.to_ascii_lowercase().contains("secureboot enabled"))
    }

    fn board_hwmon_status() -> BoardHwmonStatus {
        use std::os::unix::fs::PermissionsExt;

        let fans = crate::fans::list();
        let board_fans: Vec<_> = fans
            .iter()
            .filter(|f| {
                f.id.starts_with("hwmon:")
                    && !f.id.starts_with("hwmon:amdgpu:")
                    && !f.id.starts_with("hwmon:nouveau:")
                    && !f.id.starts_with("hwmon:i915:")
                    && !f.id.starts_with("hwmon:xe:")
            })
            .collect();
        if board_fans.is_empty() {
            return BoardHwmonStatus::NoneLoaded;
        }
        let mut any_driver_writable = false;
        let mut any_user_unwritable = false;
        let mut readonly_chip: Option<String> = None;
        if let Ok(entries) = fs::read_dir("/sys/class/hwmon") {
            for entry in entries.flatten() {
                let dir = entry.path();
                let raw_name = fs::read_to_string(dir.join("name"))
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let name = raw_name.to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "amdgpu" | "nouveau" | "i915" | "xe" | "k10temp" | "coretemp" | "nvme"
                ) {
                    continue;
                }
                for candidate in [dir.clone(), dir.join("device")] {
                    let Ok(files) = fs::read_dir(&candidate) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let fname = file.file_name();
                        let Some(fname) = fname.to_str() else {
                            continue;
                        };
                        let is_pwm = fname.strip_prefix("pwm").is_some_and(|rest| {
                            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                        });
                        if !is_pwm {
                            continue;
                        }
                        let path = file.path();
                        let driver_writable = fs::metadata(&path)
                            .map(|meta| (meta.permissions().mode() & 0o222) != 0)
                            .unwrap_or(false);
                        if !driver_writable {
                            if readonly_chip.is_none() && !raw_name.is_empty() {
                                readonly_chip = Some(raw_name.clone());
                            }
                            continue;
                        }
                        any_driver_writable = true;
                        if fs::OpenOptions::new().write(true).open(&path).is_err() {
                            any_user_unwritable = true;
                        }
                    }
                }
            }
        }
        if !any_driver_writable && let Some(chip) = readonly_chip {
            return BoardHwmonStatus::ReadOnlyDriver {
                count: board_fans.len(),
                chip,
            };
        }
        if any_user_unwritable {
            return BoardHwmonStatus::NeedsUdev {
                count: board_fans.len(),
            };
        }
        BoardHwmonStatus::Ready {
            count: board_fans.len(),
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
        let addresses: Vec<Address> = crate::lan::addresses()
            .into_iter()
            .map(|(_, ip, prefix)| Address { ip, prefix })
            .collect();
        let verdicts = rules
            .as_deref()
            .map(|rules| verdicts(rules, port, &addresses));
        for (protocol, purpose) in [
            (Protocol::Udp, "Computer Link"),
            (Protocol::Tcp, "Computer Link phone power"),
        ] {
            let label = protocol.label();
            let allowed = verdicts
                .as_ref()
                .map(|verdicts| verdicts.tailscale(protocol));
            let ready = format!("ufw allows {label} {port} on Tailscale");
            let (mark, problem) = match allowed {
                Some(true) => {
                    setup.report(Mark::Ready, NAME, ready);
                    continue;
                }
                Some(false) => (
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
                    protocol.name(),
                    "comment",
                    purpose,
                ],
            );
            if setup.offer(&fix) {
                setup.fixed(NAME, ready);
            }
        }
        let rules_read = verdicts.is_some();
        let missing = match verdicts {
            Some(verdicts) => verdicts.lan_blocked,
            None => subnets(&addresses),
        };
        lan_firewall(setup, port, &addresses, &missing, rules_read);
    }

    /// One of this computer's LAN addresses, with its subnet's prefix length.
    #[derive(Clone, Copy)]
    struct Address {
        ip: Ipv4Addr,
        prefix: u8,
    }

    impl Address {
        fn subnet(self) -> Subnet {
            Subnet::new(self.ip, self.prefix)
        }
    }

    /// A block of IPv4 addresses: a network address with its host bits
    /// clear, and its prefix length. A single address is a /32.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Subnet {
        network: Ipv4Addr,
        prefix: u8,
    }

    impl Subnet {
        const ANYWHERE: Subnet = Subnet {
            network: Ipv4Addr::UNSPECIFIED,
            prefix: 0,
        };

        /// The subnet of `ip` with `prefix` bits.
        fn new(ip: Ipv4Addr, prefix: u8) -> Self {
            let prefix = prefix.min(32);
            Subnet {
                network: crate::lan::network(ip, prefix),
                prefix,
            }
        }

        fn contains(self, other: Subnet) -> bool {
            self.prefix <= other.prefix && Subnet::new(other.network, self.prefix) == self
        }

        /// Whether the two share an address. Two subnets either nest or
        /// don't share any.
        fn overlaps(self, other: Subnet) -> bool {
            self.contains(other) || other.contains(self)
        }

        /// The addresses of `self` that aren't in `other`, as subnets.
        fn without(self, other: Subnet) -> Vec<Subnet> {
            if !self.overlaps(other) {
                return vec![self];
            }
            if other.contains(self) {
                return Vec::new();
            }
            // `other` is inside `self`: split `self` in two and keep going.
            let half = self.prefix + 1;
            let high =
                Ipv4Addr::from(u32::from(self.network) | (1 << (31 - u32::from(self.prefix))));
            let mut out = Subnet::new(self.network, half).without(other);
            out.extend(Subnet::new(high, half).without(other));
            out
        }
    }

    impl std::fmt::Display for Subnet {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "{}/{}", self.network, self.prefix)
        }
    }

    /// `subnets` written `a.b.c.d/n, ...`.
    fn list(subnets: &[Subnet]) -> String {
        subnets
            .iter()
            .map(Subnet::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Checks that ufw lets direct LAN sessions and file transfers reach this
    /// computer's LAN `addresses`, and offers a rule for each `missing`
    /// subnet: those ufw doesn't let in when `rules_read`, or all of them
    /// when ufw's rules couldn't be read without a password.
    fn lan_firewall(
        setup: &mut Setup,
        port: u16,
        addresses: &[Address],
        missing: &[Subnet],
        rules_read: bool,
    ) {
        const NAME: &str = "Firewall (LAN)";
        if addresses.is_empty() {
            setup.report(Mark::Ready, NAME, "no LAN address to allow");
            return;
        }
        let ready = format!("ufw allows UDP {port} from the LAN");
        if missing.is_empty() {
            setup.report(Mark::Ready, NAME, ready);
            return;
        }
        let problem = if rules_read {
            format!(
                "ufw blocks UDP {port} from {}, so direct LAN sessions from there fall back to \
                 Tailscale",
                list(missing)
            )
        } else {
            format!(
                "ufw is on. Make sure it allows UDP {port} from {}",
                list(missing)
            )
        };
        // A warning, not a problem: without the LAN path, sessions still
        // work over Tailscale.
        setup.report(Mark::Warning, NAME, problem);
        let fix = lan_fix(missing, port);
        if !rules_read && setup.yes {
            // Without the rules, adding any might widen a narrower policy the
            // user chose, so `--yes` doesn't add them: only an answer does.
            setup.say(format!(
                "To fix, if ufw doesn't allow it yet: {}",
                fix.shown
            ));
        } else if setup.offer(&fix) {
            setup.fixed(NAME, ready);
        }
    }

    fn lan_fix(subnets: &[Subnet], port: u16) -> Fix {
        Fix::shell(
            format!("Allow UDP {port} from {} in ufw?", list(subnets)),
            &lan_rule_commands(subnets, port),
        )
    }

    /// The subnets of `addresses`, without repeats.
    fn subnets(addresses: &[Address]) -> Vec<Subnet> {
        let mut out: Vec<Subnet> = Vec::new();
        for address in addresses {
            let subnet = address.subnet();
            if !out.contains(&subnet) {
                out.push(subnet);
            }
        }
        out
    }

    /// Tailscale's IPv4 range: where traffic on `tailscale0` comes from.
    const TAILNET: Subnet = Subnet {
        network: Ipv4Addr::new(100, 64, 0, 0),
        prefix: 10,
    };

    /// What ufw does with Computer Link's traffic.
    #[derive(Debug, PartialEq)]
    struct Verdicts {
        /// UDP to the port on `tailscale0`: desktop sessions and file transfers.
        tailscale_udp: bool,
        /// TCP to the port on `tailscale0`: the phone power panel.
        tailscale_tcp: bool,
        /// The LAN subnets ufw doesn't let UDP to the port in from.
        lan_blocked: Vec<Subnet>,
    }

    impl Verdicts {
        /// Whether ufw lets `protocol` to the port in on `tailscale0`.
        fn tailscale(&self, protocol: Protocol) -> bool {
            match protocol {
                Protocol::Udp => self.tailscale_udp,
                Protocol::Tcp => self.tailscale_tcp,
            }
        }
    }

    /// Reads `ufw status verbose` output and decides whether ufw lets
    /// Computer Link's traffic to `port` in, over Tailscale and from each of
    /// this computer's LAN `addresses`.
    ///
    /// Tailscale traffic arrives on `tailscale0` from any Tailscale address,
    /// and LAN traffic from an address's subnet on another interface, to that
    /// address. The first IPv4 rule that matches decides, and the default
    /// incoming policy decides when none does.
    ///
    /// Over Tailscale, only rules for the whole Tailscale range decide: a
    /// rule for some Tailscale addresses is a choice about those devices, so
    /// it neither counts as letting Tailscale in nor as blocking it. From a
    /// LAN subnet, traffic counts as let in when ufw lets it in from some of
    /// the subnet, so a rule the user narrowed to one viewer is respected
    /// rather than widened.
    ///
    /// When it can't tell whether a rule applies (an allow limited to another
    /// interface, to one Tailscale address or from one source port, or a row
    /// it can't read), an allow doesn't count and a deny does, so blocked
    /// traffic is never reported as let in.
    fn verdicts(status: &str, port: u16, addresses: &[Address]) -> Verdicts {
        let ufw = Ufw::read(status);
        let blocked: Vec<Address> = addresses
            .iter()
            .copied()
            .filter(|&address| !ufw.lets_in(Protocol::Udp, port, Via::Lan(address)))
            .collect();
        Verdicts {
            tailscale_udp: ufw.lets_in(Protocol::Udp, port, Via::Tailscale),
            tailscale_tcp: ufw.lets_in(Protocol::Tcp, port, Via::Tailscale),
            lan_blocked: subnets(&blocked),
        }
    }

    /// The IPv4 incoming rules in `ufw status verbose`, in order, and the
    /// default incoming policy.
    struct Ufw {
        default_allows: bool,
        rules: Vec<Rule>,
    }

    struct Rule {
        /// Whether the rule lets traffic in (`ALLOW` or `LIMIT`) rather than
        /// dropping it (`DENY` or `REJECT`).
        allows: bool,
        /// The destination address; any of this computer's when unset.
        to: Option<Subnet>,
        /// The destination ports and the protocol.
        ports: Ports,
        /// The interface it is limited to.
        interface: Option<String>,
        from: Subnet,
        /// Whether it is limited to a source port.
        from_port: bool,
    }

    /// The ports and protocol a rule covers.
    struct Ports {
        /// Port ranges (a single port is a range of one); any port when unset.
        ranges: Option<Vec<(u16, u16)>>,
        protocol: Protocols,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Protocol {
        Udp,
        Tcp,
    }

    impl Protocol {
        /// The name ufw uses.
        fn name(self) -> &'static str {
            match self {
                Protocol::Udp => "udp",
                Protocol::Tcp => "tcp",
            }
        }

        fn label(self) -> &'static str {
            match self {
                Protocol::Udp => "UDP",
                Protocol::Tcp => "TCP",
            }
        }
    }

    /// The protocols a rule covers.
    #[derive(Clone, Copy, PartialEq)]
    enum Protocols {
        Any,
        Only(Protocol),
        /// Another protocol, such as `esp`.
        Other,
    }

    impl Protocols {
        fn read(name: &str) -> Self {
            match name {
                "udp" => Protocols::Only(Protocol::Udp),
                "tcp" => Protocols::Only(Protocol::Tcp),
                _ => Protocols::Other,
            }
        }
    }

    /// Where the traffic comes in.
    #[derive(Clone, Copy)]
    enum Via {
        /// On `tailscale0`, from any Tailscale address to this computer's.
        Tailscale,
        /// On another interface, from this address's subnet to the address.
        Lan(Address),
    }

    /// Whether a rule applies to traffic, going by what the status shows.
    #[derive(Clone, Copy, PartialEq)]
    enum Applies {
        Surely,
        /// It might: which interface or address the traffic uses, or its
        /// source port, isn't known here.
        Maybe,
        No,
    }

    impl Ufw {
        fn read(status: &str) -> Self {
            let default_allows = status
                .lines()
                .filter_map(|line| line.trim().strip_prefix("Default:"))
                .flat_map(|policies| policies.split(','))
                .find(|policy| policy.contains("(incoming)"))
                .is_some_and(|policy| policy.trim().starts_with("allow"));
            Ufw {
                default_allows,
                rules: status.lines().filter_map(Rule::read).collect(),
            }
        }

        /// Whether ufw lets `protocol` to `port` in `via`.
        fn lets_in(&self, protocol: Protocol, port: u16, via: Via) -> bool {
            // The LAN sources no rule has decided yet.
            let mut left = match via {
                Via::Tailscale => Vec::new(),
                Via::Lan(address) => vec![address.subnet()],
            };
            for rule in &self.rules {
                if !rule.reaches(protocol, port) {
                    continue;
                }
                let applies = rule.applies(via);
                if applies == Applies::No {
                    continue;
                }
                match via {
                    Via::Tailscale => {
                        if !rule.from.contains(TAILNET) {
                            continue;
                        }
                        if !rule.allows {
                            return false;
                        }
                        if applies == Applies::Surely {
                            return true;
                        }
                    }
                    Via::Lan(_) if rule.allows => {
                        if applies == Applies::Surely
                            && left.iter().any(|subnet| subnet.overlaps(rule.from))
                        {
                            return true;
                        }
                    }
                    Via::Lan(_) => {
                        left = left
                            .into_iter()
                            .flat_map(|subnet| subnet.without(rule.from))
                            .collect();
                        if left.is_empty() {
                            return false;
                        }
                    }
                }
            }
            self.default_allows
        }
    }

    impl Rule {
        /// Reads one row of the rules table: `To Action [Direction] From`,
        /// where To is `[address] [ports[/protocol]] [on interface]` and From
        /// is `address [ports[/protocol]]`, and either address may carry the
        /// protocol instead (`Anywhere/udp`, `192.168.1.0/24/udp`). An
        /// application profile's name and the `(log)` mark are ignored. IPv6
        /// rows and outgoing and routed rules are left out. An allow it can't
        /// read is left out too, and a deny it can't read is taken to block
        /// everything.
        fn read(line: &str) -> Option<Self> {
            // Drop the comment ufw prints after `#`.
            let line = line.split('#').next().unwrap_or("");
            if line.contains("(v6)") {
                return None;
            }
            let line = without_parentheses(line);
            let words: Vec<&str> = line.split_whitespace().collect();
            let action = words
                .iter()
                .position(|w| matches!(*w, "ALLOW" | "LIMIT" | "DENY" | "REJECT"))?;
            let allows = matches!(words[action], "ALLOW" | "LIMIT");
            let mut from = &words[action + 1..];
            match from.first() {
                Some(&"IN") => from = &from[1..],
                Some(&("OUT" | "FWD")) => return None,
                _ => {}
            }
            let to = &words[..action];
            if to.iter().chain(from).any(|word| {
                word.split('/')
                    .next()
                    .is_some_and(|ip| ip.parse::<Ipv6Addr>().is_ok())
            }) {
                return None;
            }
            Self::parse(allows, to, from).or_else(|| (!allows).then(Self::deny_everything))
        }

        fn parse(allows: bool, to: &[&str], from: &[&str]) -> Option<Self> {
            let (to, interface) = match to {
                [rest @ .., "on", name] => (rest, Some(name.to_string())),
                _ => (to, None),
            };
            let (to, from) = (Side::read(to)?, Side::read(from)?);
            let protocol = match to.ports.protocol {
                Protocols::Any => from.ports.protocol,
                protocol => protocol,
            };
            Some(Rule {
                allows,
                to: Some(to.address).filter(|to| to.prefix > 0),
                ports: Ports {
                    ranges: to.ports.ranges,
                    protocol,
                },
                interface,
                from: from.address,
                from_port: from.ports.ranges.is_some(),
            })
        }

        fn deny_everything() -> Self {
            Rule {
                allows: false,
                to: None,
                ports: Ports {
                    ranges: None,
                    protocol: Protocols::Any,
                },
                interface: None,
                from: Subnet::ANYWHERE,
                from_port: false,
            }
        }

        /// Whether the rule covers `protocol` to `port`.
        fn reaches(&self, protocol: Protocol, port: u16) -> bool {
            let protocol = match self.ports.protocol {
                Protocols::Any => true,
                Protocols::Only(only) => only == protocol,
                Protocols::Other => false,
            };
            protocol
                && self.ports.ranges.as_ref().is_none_or(|ranges| {
                    ranges
                        .iter()
                        .any(|&(low, high)| (low..=high).contains(&port))
                })
        }

        /// Whether the rule applies to traffic coming in `via`, going by its
        /// interface, destination and source port.
        fn applies(&self, via: Via) -> Applies {
            let mut surely = !self.from_port;
            match via {
                Via::Tailscale => {
                    if self
                        .interface
                        .as_ref()
                        .is_some_and(|name| name != "tailscale0")
                    {
                        return Applies::No;
                    }
                    if let Some(to) = self.to {
                        if !to.overlaps(TAILNET) {
                            return Applies::No;
                        }
                        // This computer's Tailscale address is somewhere in
                        // the range, but which one isn't known here.
                        surely &= to.contains(TAILNET);
                    }
                }
                Via::Lan(address) => {
                    match self.interface.as_deref() {
                        Some("tailscale0") => return Applies::No,
                        // Which interface the address is on isn't known here.
                        Some(_) => surely = false,
                        None => {}
                    }
                    if self
                        .to
                        .is_some_and(|to| !to.contains(Subnet::new(address.ip, 32)))
                    {
                        return Applies::No;
                    }
                }
            }
            if surely {
                Applies::Surely
            } else {
                Applies::Maybe
            }
        }
    }

    /// One side of a rule, To or From without the interface.
    struct Side {
        address: Subnet,
        ports: Ports,
    }

    impl Side {
        /// Reads `[address] [ports[/protocol]]`, or `address/protocol`.
        fn read(words: &[&str]) -> Option<Self> {
            match words {
                [one] => Some(match parse_address(one) {
                    Some((address, protocol)) => Side {
                        address,
                        ports: Ports {
                            ranges: None,
                            protocol,
                        },
                    },
                    None => Side {
                        address: Subnet::ANYWHERE,
                        ports: parse_ports(one)?,
                    },
                }),
                [address, ports] => match parse_address(address)? {
                    (address, Protocols::Any) => Some(Side {
                        address,
                        ports: parse_ports(ports)?,
                    }),
                    _ => None,
                },
                _ => None,
            }
        }
    }

    /// `line` without anything in parentheses: an application profile's
    /// name such as `(Apache Full)`, and the `(log)` or `(log-all)` mark.
    fn without_parentheses(line: &str) -> String {
        let mut depth = 0usize;
        line.chars()
            .filter(|&c| {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth = depth.saturating_sub(1);
                        return false;
                    }
                    _ => {}
                }
                depth == 0
            })
            .collect()
    }

    /// `Anywhere`, an address or a CIDR subnet, optionally followed by
    /// `/protocol`.
    fn parse_address(text: &str) -> Option<(Subnet, Protocols)> {
        let (text, protocol) = match text.rsplit_once('/') {
            Some((rest, name)) if !name.bytes().all(|b| b.is_ascii_digit()) => {
                (rest, Protocols::read(name))
            }
            _ => (text, Protocols::Any),
        };
        if text == "Anywhere" {
            return Some((Subnet::ANYWHERE, protocol));
        }
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, prefix.parse().ok().filter(|p| *p <= 32)?),
            None => (text, 32),
        };
        Some((Subnet::new(address.parse().ok()?, prefix), protocol))
    }

    /// ufw's port column (`47820/udp`, `47820`, `47000:48000/udp`,
    /// `22,47820/udp`).
    fn parse_ports(text: &str) -> Option<Ports> {
        let (ports, protocol) = match text.split_once('/') {
            Some((ports, name)) => (ports, Protocols::read(name)),
            None => (text, Protocols::Any),
        };
        let ranges = ports
            .split(',')
            .map(|part| match part.split_once(':') {
                Some((low, high)) => Some((low.parse().ok()?, high.parse().ok()?)),
                None => part.parse().ok().map(|port| (port, port)),
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Ports {
            ranges: Some(ranges),
            protocol,
        })
    }

    /// The shell line that adds an allow rule for each of `subnets`.
    fn lan_rule_commands(subnets: &[Subnet], port: u16) -> String {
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
        super::unix_install(setup).await
    }

    async fn host(setup: &mut Setup, settings: &Settings, updated: bool) {
        let stopped_note = if !settings.autostart {
            "off. Turn on Host at sign-in in the launcher to host this computer"
        } else if hosting::graphical_session() {
            "stopped for this login. Click Start hosting in the launcher"
        } else {
            "starts when you sign in to an X11 desktop"
        };
        super::unix_host(setup, updated, stopped_note).await;
    }

    fn chrome(setup: &mut Setup, registration: &Registration, exe: &Path) -> Result<()> {
        super::unix_chrome(setup, registration, exe)
    }

    pub async fn uninstall(chrome_user_data_dir: Option<PathBuf>) -> Result<()> {
        super::unix_uninstall(
            chrome_user_data_dir,
            "Removed Computer Link's installed copy, terminal command and startup entry.",
        )
        .await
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

        /// A LAN address written `a.b.c.d/n`.
        fn address(text: &str) -> Address {
            let (ip, prefix) = text.split_once('/').unwrap();
            Address {
                ip: ip.parse().unwrap(),
                prefix: prefix.parse().unwrap(),
            }
        }

        fn written(subnets: &[Subnet]) -> Vec<String> {
            subnets.iter().map(Subnet::to_string).collect()
        }

        fn missing(rules: &str, addresses: &[&str]) -> Vec<String> {
            let addresses: Vec<Address> = addresses.iter().map(|a| address(a)).collect();
            written(&verdicts(rules, 47820, &addresses).lan_blocked)
        }

        fn with(rule: &str) -> String {
            format!("{STATUS}{rule}\n")
        }

        /// `ufw status verbose` output with the given default incoming
        /// policy and rule rows.
        fn ufw(default: &str, rows: &str) -> String {
            format!(
                "Status: active
Logging: on (low)
Default: {default} (incoming), allow (outgoing), disabled (routed)
New profiles: skip

To                         Action      From
--                         ------      ----
{rows}"
            )
        }

        struct Case {
            name: &'static str,
            status: String,
            lan: &'static [&'static str],
            udp: bool,
            tcp: bool,
            blocked: &'static [&'static str],
        }

        #[test]
        fn verdicts_agree_for_each_rule_shape() {
            const LAN: &[&str] = &["192.168.1.20/24"];
            const SUBNET: &[&str] = &["192.168.1.0/24"];
            let case = |name, status, udp, tcp, blocked| Case {
                name,
                status,
                lan: LAN,
                udp,
                tcp,
                blocked,
            };
            let cases = [
                case(
                    "Computer Link's own rules on a deny default",
                    STATUS.to_string(),
                    true,
                    true,
                    SUBNET,
                ),
                case("default allow", ufw("allow", ""), true, true, &[]),
                case("default deny", ufw("deny", ""), false, false, SUBNET),
                case("default reject", ufw("reject", ""), false, false, SUBNET),
                case(
                    "a rule not limited to an interface counts everywhere",
                    ufw(
                        "deny",
                        "47820/udp                  ALLOW IN    Anywhere\n",
                    ),
                    true,
                    false,
                    &[],
                ),
                case(
                    "a rule limited to another interface doesn't count",
                    ufw(
                        "deny",
                        "47820/udp on eth0          ALLOW IN    Anywhere\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "a port range on tailscale0",
                    ufw(
                        "deny",
                        "47000:48000/udp on tailscale0 ALLOW IN Anywhere\n",
                    ),
                    true,
                    false,
                    SUBNET,
                ),
                case(
                    "a port list on tailscale0",
                    ufw(
                        "deny",
                        "22,47820/tcp on tailscale0 ALLOW IN    Anywhere\n",
                    ),
                    false,
                    true,
                    SUBNET,
                ),
                case(
                    "a range that misses the port",
                    ufw(
                        "deny",
                        "47821:48000/udp            ALLOW IN    Anywhere\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "everything on tailscale0",
                    ufw(
                        "deny",
                        "Anywhere on tailscale0     ALLOW IN    Anywhere\n",
                    ),
                    true,
                    true,
                    SUBNET,
                ),
                case(
                    "everything from the LAN subnet",
                    ufw(
                        "deny",
                        "Anywhere                   ALLOW IN    192.168.1.0/24\n",
                    ),
                    false,
                    false,
                    &[],
                ),
                case(
                    "a deny above an allow",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     Anywhere
47820/udp on tailscale0    ALLOW IN    Anywhere
47820/tcp on tailscale0    ALLOW IN    Anywhere
47820/udp                  ALLOW IN    192.168.1.0/24
",
                    ),
                    false,
                    true,
                    SUBNET,
                ),
                case(
                    "a reject above an allow",
                    ufw(
                        "deny",
                        "47820/tcp on tailscale0    REJECT IN   Anywhere
47820/tcp on tailscale0    ALLOW IN    Anywhere
47820/udp on tailscale0    ALLOW IN    Anywhere
",
                    ),
                    true,
                    false,
                    SUBNET,
                ),
                case(
                    "a deny on a default allow",
                    ufw(
                        "allow",
                        "47820/udp                  DENY IN     Anywhere\n",
                    ),
                    false,
                    true,
                    SUBNET,
                ),
                case(
                    "a deny on another interface still counts for the LAN",
                    ufw(
                        "allow",
                        "47820/udp on eth0          DENY IN     Anywhere\n",
                    ),
                    true,
                    true,
                    SUBNET,
                ),
                case(
                    "an allow above a deny",
                    ufw(
                        "deny",
                        "47820/udp                  ALLOW IN    Anywhere
47820/udp                  DENY IN     Anywhere
",
                    ),
                    true,
                    false,
                    &[],
                ),
                case(
                    "a deny for one viewer leaves the rest of the subnet",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     192.168.1.5
47820/udp                  ALLOW IN    192.168.1.0/24
",
                    ),
                    false,
                    false,
                    &[],
                ),
                case(
                    "limit rules let traffic in",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    LIMIT IN    Anywhere
47820/tcp on tailscale0    LIMIT IN    Anywhere
47820/udp                  LIMIT IN    192.168.1.0/24
",
                    ),
                    true,
                    true,
                    &[],
                ),
                case(
                    "IPv6-only rules don't count",
                    ufw(
                        "deny",
                        "47820/udp (v6) on tailscale0 ALLOW IN  Anywhere (v6)
47820/tcp (v6) on tailscale0 ALLOW IN  Anywhere (v6)
47820/udp (v6)             ALLOW IN    Anywhere (v6)
",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "an IPv6 deny doesn't block IPv4",
                    ufw(
                        "allow",
                        "47820/udp (v6)             DENY IN     Anywhere (v6)\n",
                    ),
                    true,
                    true,
                    &[],
                ),
                case(
                    "comments after # are ignored",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    ALLOW IN    Anywhere                   # DENY IN Anywhere
47820/tcp on tailscale0    DENY IN     Anywhere                   # ALLOW IN Anywhere
",
                    ),
                    true,
                    false,
                    SUBNET,
                ),
                case(
                    "an allow to one Tailscale address can't be confirmed",
                    ufw(
                        "deny",
                        "100.101.102.103 47820/udp on tailscale0 ALLOW IN Anywhere\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "outgoing and routed rules don't count",
                    ufw(
                        "deny",
                        "47820/udp                  ALLOW OUT   Anywhere on tailscale0
47820/udp                  ALLOW FWD   192.168.1.0/24
",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "a port-less rule with the protocol on the source",
                    ufw(
                        "allow",
                        "Anywhere                   DENY IN     192.168.1.0/24/udp\n",
                    ),
                    true,
                    true,
                    SUBNET,
                ),
                case(
                    "a port-less rule with the protocol on the destination",
                    ufw(
                        "deny",
                        "192.168.1.20/udp           ALLOW IN    Anywhere\n",
                    ),
                    false,
                    false,
                    &[],
                ),
                case(
                    "a port-less rule with the protocol on both sides",
                    ufw(
                        "deny",
                        "Anywhere/udp               ALLOW IN    Anywhere/udp\n",
                    ),
                    true,
                    false,
                    &[],
                ),
                case(
                    "a port-less protocol rule for another protocol",
                    ufw(
                        "deny",
                        "Anywhere/esp               ALLOW IN    Anywhere/esp\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "logged rules are read",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    ALLOW IN    Anywhere                   (log)
47820/tcp on tailscale0    DENY IN     Anywhere                   (log-all) # ALLOW IN Anywhere
47820/udp                  ALLOW IN    192.168.1.0/24             (log)
",
                    ),
                    true,
                    false,
                    &[],
                ),
                case(
                    "application profile rows are read by their ports",
                    ufw(
                        "deny",
                        "47820/udp (Computer Link)  ALLOW IN    Anywhere
80,443/tcp (Apache Full)   ALLOW IN    Anywhere
47820/udp (Computer Link (v6)) ALLOW IN Anywhere (v6)
",
                    ),
                    true,
                    false,
                    &[],
                ),
                case(
                    "an application profile deny blocks",
                    ufw(
                        "allow",
                        "47820/udp (My Game Server) DENY IN     Anywhere\n",
                    ),
                    false,
                    true,
                    SUBNET,
                ),
                case(
                    "a deny it can't read blocks everything",
                    ufw(
                        "allow",
                        "something-new              DENY IN     Anywhere\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "an allow it can't read doesn't count",
                    ufw(
                        "deny",
                        "something-new              ALLOW IN    Anywhere\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "an allow from one Tailscale address doesn't count for Tailscale",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    ALLOW IN    100.100.1.1\n",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "an allow from the whole Tailscale range or wider counts",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    ALLOW IN    100.64.0.0/10
47820/tcp                  ALLOW IN    100.0.0.0/8
",
                    ),
                    true,
                    true,
                    SUBNET,
                ),
                case(
                    "a deny for some Tailscale addresses above a broad allow",
                    ufw(
                        "deny",
                        "47820/udp on tailscale0    DENY IN     100.100.1.1
47820/udp on tailscale0    ALLOW IN    Anywhere
",
                    ),
                    true,
                    false,
                    SUBNET,
                ),
                case(
                    "a deny for the whole Tailscale range above an allow",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     100.64.0.0/10
47820/udp on tailscale0    ALLOW IN    Anywhere
47820/udp                  ALLOW IN    192.168.1.0/24
",
                    ),
                    false,
                    false,
                    &[],
                ),
                case(
                    "an allow for one Tailscale address above a broad deny",
                    ufw(
                        "allow",
                        "47820/udp on tailscale0    ALLOW IN    100.100.1.1
47820/udp on tailscale0    DENY IN     Anywhere
",
                    ),
                    false,
                    true,
                    &[],
                ),
                case(
                    "a deny for half the subnet leaves an allow in the other half",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     192.168.1.0/25
47820/udp                  ALLOW IN    192.168.1.200
",
                    ),
                    false,
                    false,
                    &[],
                ),
                case(
                    "a deny for half the subnet hides an allow inside that half",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     192.168.1.0/25
47820/udp                  ALLOW IN    192.168.1.5
",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "denies for both halves of the subnet block it",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     192.168.1.128/25
47820/udp                  DENY IN     192.168.1.0/25
47820/udp                  ALLOW IN    192.168.1.0/24
",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                case(
                    "a deny for a wider subnet blocks it",
                    ufw(
                        "deny",
                        "47820/udp                  DENY IN     192.168.0.0/16
47820/udp                  ALLOW IN    192.168.1.0/24
",
                    ),
                    false,
                    false,
                    SUBNET,
                ),
                Case {
                    name: "a narrower LAN rule covers part of one subnet only",
                    status: ufw(
                        "deny",
                        "47820/udp                  ALLOW IN    192.168.1.5\n",
                    ),
                    lan: &["192.168.1.20/24", "10.1.0.4/16"],
                    udp: false,
                    tcp: false,
                    blocked: &["10.1.0.0/16"],
                },
            ];
            for case in cases {
                let lan: Vec<Address> = case.lan.iter().map(|a| address(a)).collect();
                let got = verdicts(&case.status, 47820, &lan);
                assert_eq!(
                    got.tailscale_udp, case.udp,
                    "{}: UDP on Tailscale",
                    case.name
                );
                assert_eq!(
                    got.tailscale_tcp, case.tcp,
                    "{}: TCP on Tailscale",
                    case.name
                );
                assert_eq!(
                    written(&got.lan_blocked),
                    case.blocked,
                    "{}: LAN",
                    case.name
                );
            }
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
        fn offers_one_rule_per_missing_subnet() {
            let subnets = [
                address("192.168.1.0/24").subnet(),
                address("169.254.0.0/16").subnet(),
            ];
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

    pub fn microphone(setup: &mut Setup) {
        if crate::usbip::client().is_some() {
            setup.report(Mark::Ready, "Microphone", "usbip-win2 client found");
        } else {
            setup.report(
                Mark::Note,
                "Microphone",
                "Optional host input. Install the usbip-win2 client from https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1 or use an existing virtual cable.",
            );
        }
    }

    pub fn controllers(setup: &mut Setup) {
        const NAME: &str = "Game controllers";
        if crate::gamepad::host_features().supported {
            setup.report(Mark::Ready, NAME, "Virtual controller backend available");
        } else {
            setup.report(
                Mark::Warning, NAME,
                "Install the usbip-win2 client with drivers/microphone/windows/setup.ps1 to host controllers in Game mode.",
            );
        }
    }

    pub fn fans(setup: &mut Setup) {
        const NAME: &str = "Motherboard fans";
        let fans = crate::fans::list();
        let board_fans: Vec<_> = fans
            .iter()
            .filter(|f| f.id.starts_with("asushw:") || f.id.starts_with("acpi:"))
            .collect();
        if !board_fans.is_empty() {
            let controllable = board_fans.iter().filter(|f| f.controllable).count();
            if controllable > 0 {
                setup.report(
                    Mark::Ready,
                    NAME,
                    format!("{controllable} CPU/case fan control(s) ready"),
                );
            } else {
                setup.report(
                    Mark::Note,
                    NAME,
                    format!("{} read-only ACPI fan sensor(s)", board_fans.len()),
                );
            }
            return;
        }
        let has_asushw = super::output(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "if (Get-CimClass -Namespace root/WMI -ClassName ASUSHW -ErrorAction SilentlyContinue) { 'yes' }",
            ],
        )
        .is_some_and(|out| out.trim() == "yes");
        if has_asushw {
            setup.report(
                Mark::Warning,
                NAME,
                "ASUS motherboard WMI (ASUSHW) detected, but reading and controlling CPU/case fans requires running the host as administrator",
            );
        }
    }

    pub fn finish(setup: &mut Setup) -> Result<()> {
        let exe = std::env::current_exe()?;
        program_path(setup, &exe)?;
        gstreamer_path(setup)?;
        firewall(setup, Settings::read()?.port, &exe);
        input_helper(setup, &exe)?;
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

    /// Like `elevated`, for a PowerShell script.
    fn elevated_script(question: &str, shown: &str, script: &str) -> Fix {
        let outer = format!(
            "$p = Start-Process -FilePath powershell.exe -Verb RunAs -Wait -PassThru \
             -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', \
             '-EncodedCommand', '{}'; exit $p.ExitCode",
            encoded_command(script)
        );
        let encoded = encoded_command(&outer);
        let mut fix = Fix::new(
            question,
            "powershell",
            &["-NoProfile", "-EncodedCommand", &encoded],
        );
        fix.shown = shown.into();
        fix
    }

    /// Offers the helper that lets viewers use windows with administrator
    /// rights, such as Task Manager.
    fn input_helper(setup: &mut Setup, exe: &Path) -> Result<()> {
        use crate::input_helper::{self, Setup as State};
        const NAME: &str = "Administrator windows";
        const READY: &str = "viewers can click and type in them";
        match input_helper::setup_state(exe)? {
            State::Ready => setup.report(Mark::Ready, NAME, READY),
            State::NotNeeded => setup.report(
                Mark::Note,
                NAME,
                "this account has no separate administrator rights, so there is nothing to set up",
            ),
            State::Unavailable => setup.report(
                Mark::Note,
                NAME,
                "this build has no input helper, so they ignore viewers",
            ),
            State::Missing => {
                setup.report(
                    Mark::Warning,
                    NAME,
                    "Task Manager, Windows Security prompts and other windows with \
                     administrator rights ignore clicks and keys from viewers",
                );
                // Removed when this returns, after the elevated script has copied it.
                let dir = tempfile::tempdir()?;
                let staged = dir.path().join("computer-link-input.exe");
                std::fs::write(&staged, input_helper::program())?;
                let fix = elevated_script(
                    "Install the input helper? It passes mouse and keyboard input on with \
                     administrator rights during desktop sessions, so anyone you let control this \
                     computer can use those windows. Windows will ask for administrator permission.",
                    "install the Computer Link input helper in Program Files and a scheduled task \
                     that runs it, as an administrator",
                    &input_helper::install_script(exe, &staged)?,
                );
                if setup.offer(&fix) && input_helper::setup_state(exe)? == State::Ready {
                    setup.fixed(NAME, READY);
                }
            }
        }
        Ok(())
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
        crate::single_thread_runtime()?.block_on(crate::hosting::uninstall())?;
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
        if let Some(script) = crate::input_helper::remove_script() {
            let fix = elevated_script(
                "Remove the input helper? Windows will ask for administrator permission.",
                "remove the Computer Link input helper and its scheduled task as an administrator",
                &script,
            );
            if Setup::new(false, yes).offer(&fix) {
                println!("Removed the input helper.");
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
    use std::path::{Path, PathBuf};

    use anyhow::Result;

    use super::{Fix, Mark, Setup, Tailscale, find_program};
    use crate::chrome::Registration;
    use crate::hosting;
    use crate::profile::Profile;
    use crate::settings::Settings;

    pub const HARDWARE_HINT: &str = "No hardware encoder found. Install GStreamer with Homebrew \
        (`brew install gstreamer`) for Apple VideoToolbox hardware encoding.";

    pub fn controllers(setup: &mut Setup) {
        setup.report(
            Mark::Note,
            "Game controllers",
            "viewer ready; macOS hosts cannot create virtual controllers",
        );
    }

    fn find_brew() -> Option<PathBuf> {
        find_program("brew").or_else(|| {
            ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })
    }

    pub fn gstreamer_fix(setup: &Setup, missing: &[String]) -> Option<Fix> {
        if let Some(brew) = find_brew() {
            return Some(Fix::new(
                "Install GStreamer plugins with Homebrew?",
                brew,
                &["install", "gstreamer"],
            ));
        }
        setup.say(format!(
            "Install Homebrew from https://brew.sh, then run `brew install gstreamer` to provide {}.",
            missing.join(", ")
        ));
        None
    }

    pub fn tailscale_fix(setup: &Setup, state: &Tailscale) -> Option<Fix> {
        match state {
            Tailscale::Missing => {
                if let Some(brew) = find_brew() {
                    return Some(Fix::new(
                        "Install Tailscale with Homebrew?",
                        brew,
                        &["install", "--cask", "tailscale"],
                    ));
                }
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

    pub fn permissions(setup: &mut Setup) {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        // SAFETY: both functions take no arguments and query read-only TCC status.
        let screen_ok = unsafe { CGPreflightScreenCaptureAccess() };
        let ax_ok = unsafe { AXIsProcessTrusted() };

        if screen_ok {
            setup.report(Mark::Ready, "Screen Recording", "allowed");
        } else {
            setup.report(
                Mark::Warning,
                "Screen Recording",
                "not granted yet (needed to host this Mac's screen; viewing other computers works)",
            );
            setup.say(
                "Grant access in System Settings > Privacy & Security > Screen & System Audio Recording.",
            );
            let fix = Fix::new(
                "Open Screen Recording settings now?",
                "open",
                &["x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"],
            );
            if setup.interactive && !setup.yes {
                let _ = setup.offer(&fix);
            }
        }

        if ax_ok {
            setup.report(Mark::Ready, "Accessibility", "allowed");
        } else {
            setup.report(
                Mark::Warning,
                "Accessibility",
                "not granted yet (needed for remote keyboard and mouse control when hosting, \
                 and to send Cmd+Tab to another computer from a session)",
            );
            setup.say("Grant access in System Settings > Privacy & Security > Accessibility.");
            let fix = Fix::new(
                "Open Accessibility settings now?",
                "open",
                &["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"],
            );
            if setup.interactive && !setup.yes {
                let _ = setup.offer(&fix);
            }
        }
    }

    pub fn audio(setup: &mut Setup) {
        const NAME: &str = "Desktop audio";
        if crate::media::host_audio(Profile::Work).is_some() {
            setup.report(
                Mark::Ready,
                NAME,
                "ScreenCaptureKit or loopback capture available",
            );
        } else {
            setup.report(
                Mark::Note,
                NAME,
                "optional: install BlackHole (`brew install blackhole-2ch`) and route system output \
                 through a Multi-Output Device to stream this Mac's audio",
            );
        }
    }

    fn firewall(setup: &mut Setup) {
        const NAME: &str = "Firewall";
        let Some(state) = super::output(
            "/usr/libexec/ApplicationFirewall/socketfilterfw",
            &["--getglobalstate"],
        ) else {
            return;
        };
        if state.to_ascii_lowercase().contains("enabled") {
            setup.report(
                Mark::Note,
                NAME,
                "macOS Application Firewall is on (Tailscale works over utun; allow incoming \
                 connections for computer-link if prompted)",
            );
        } else {
            setup.report(Mark::Ready, NAME, "macOS Application Firewall is off");
        }
    }

    /// The rest of the setup, after the system checks.
    pub async fn finish(setup: &mut Setup, chrome_user_data_dir: Option<PathBuf>) -> Result<()> {
        let settings = Settings::read()?;
        firewall(setup);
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

    async fn install(setup: &mut Setup) -> Result<bool> {
        super::unix_install(setup).await
    }

    async fn host(setup: &mut Setup, settings: &Settings, updated: bool) {
        let stopped_note = if !settings.autostart {
            "off. Turn on Host at sign-in in the launcher to host this Mac"
        } else {
            "stopped for this login. Click Start hosting in the launcher"
        };
        super::unix_host(setup, updated, stopped_note).await;
    }

    fn chrome(setup: &mut Setup, registration: &Registration, exe: &Path) -> Result<()> {
        super::unix_chrome(setup, registration, exe)
    }

    pub async fn uninstall(chrome_user_data_dir: Option<PathBuf>) -> Result<()> {
        super::unix_uninstall(
            chrome_user_data_dir,
            "Removed Computer Link's installed copy, terminal command and LaunchAgents.",
        )
        .await
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn unix_install(setup: &mut Setup) -> Result<bool> {
    const NAME: &str = "Install";
    let exe = crate::hosting::binary_path()?;
    let needed = crate::hosting::install_needed()?;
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
    crate::hosting::install().await?;
    setup.report(Mark::Ready, NAME, exe.display());
    Ok(needed.contains(&"update the installed copy"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn unix_host(setup: &mut Setup, updated: bool, stopped_note: &str) {
    const NAME: &str = "Background host";
    let state = match crate::hosting::status().await {
        Ok(state) => state,
        Err(e) => {
            setup.report(Mark::Warning, NAME, format!("{e:#}"));
            return;
        }
    };
    match &state {
        crate::hosting::State::Ready(address) => {
            setup.report(Mark::Ready, NAME, format!("ready at {address}"))
        }
        crate::hosting::State::Busy(who) => {
            setup.report(Mark::Ready, NAME, format!("in a session with {who}"))
        }
        crate::hosting::State::Starting => setup.report(Mark::Note, NAME, "starting"),
        crate::hosting::State::Waiting(why) => {
            setup.report(Mark::Warning, NAME, format!("waiting: {why}"))
        }
        crate::hosting::State::Blocked(why) => setup.report(Mark::Problem, NAME, why),
        crate::hosting::State::Stopped => setup.report(Mark::Note, NAME, stopped_note),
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
            crate::hosting::stop().await?;
            crate::hosting::start().await
        }
        .await
        {
            Ok(()) => setup.say("Restarted the background host."),
            Err(e) => setup.say(format!("Could not restart the background host: {e:#}")),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unix_chrome(
    setup: &mut Setup,
    registration: &crate::chrome::Registration,
    exe: &std::path::Path,
) -> Result<()> {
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
    chrome_steps(setup);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn unix_uninstall(chrome_user_data_dir: Option<PathBuf>, removed_msg: &str) -> Result<()> {
    crate::hosting::uninstall().await?;
    println!("{removed_msg}");
    let registration = crate::chrome::Registration::new(chrome_user_data_dir)?;
    registration.uninstall()?;
    println!("Removed the Chrome companion. Remove the extension in chrome://extensions.");
    unregister_agents();
    println!("Your preferences and shared folders are kept.");
    Ok(())
}

/// Other Unix/// Other Unix systems: checks only, with hints.
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod other {
    use super::{Fix, Mark, Setup, Tailscale};

    pub const HARDWARE_HINT: &str = "No hardware encoder found.";

    pub fn controllers(setup: &mut Setup) {
        setup.report(
            Mark::Note,
            "Game controllers",
            "viewer only on this platform",
        );
    }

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
