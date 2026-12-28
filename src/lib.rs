//! Computer Link: remote desktop, file transfer and folder sync between your own
//! computers. `src/main.rs` (the `computer-link` program) calls [`main`].

mod activity;
mod agents;
mod backup;
mod benchmark;
mod budget;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod chrome;
mod client;
mod clipboard;
mod computer_use;
mod config;
mod cursor;
mod display_topology;
mod displays;
mod events;
mod fans;
mod framelink;
mod gamepad;
mod gui;
mod hardware;
mod history;
mod host;
mod hosting;
#[cfg(any(windows, test))]
mod input_helper;
mod lan;
mod launcher;
mod load;
mod maintenance;
mod mcp;
mod media;
mod microphone;
mod monitors;
mod net;
mod pacer;
mod peer;
mod performance;
mod phone;
mod pool;
mod power;
mod preview;
mod profile;
mod proto;
#[cfg(target_os = "linux")]
mod randr;
mod remote_terminal;
mod routes;
#[cfg(target_os = "linux")]
mod screen;
mod seat;
mod settings;
mod sync;
mod tailnet;
mod tailscale_log;
mod telemetry;
mod terminal;
mod traffic;
mod transfer;
#[cfg(windows)]
mod tray;
mod trust;
mod update;
#[cfg(any(windows, test))]
mod usbip;

use anyhow::Result;
#[cfg(target_os = "linux")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};

use profile::{FpsPreference, Profile};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// The program's file name, without `.exe`.
pub const PROGRAM: &str = "computer-link";
/// The terminal command, linked to (or, on Windows, a shim for) [`PROGRAM`].
pub const COMMAND: &str = "cl";

/// Remote desktop for your own devices over Tailscale or your LAN.
/// Run without a command to open Computer Link. When automatic updates are
/// enabled, launching from a terminal checks for updates first.

#[derive(Parser)]
#[command(version = env!("COMPUTER_LINK_VERSION"), bin_name = COMMAND)]
struct Cli {
    /// Open or restart the app window without checking for updates or running
    /// setup first. Setting COMPUTER_LINK_SKIP_CHECKS=1 does the same.
    #[arg(long)]
    skip_checks: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show running and installed revisions, failures and Tailscale reachability.
    Health {
        /// Request an update on this named Tailscale host.
        #[arg(long)]
        retry: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
    },
    /// Measure local 1080p60 H.264 encode and decode without screen capture.
    Benchmark,
    /// Explain recent streaming samples and optionally check a Tailscale host.
    Diagnose {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
    },
    /// Search local operation history by device, activity or result.
    History { query: Option<String> },
    /// Verify a mirror or snapshot and restore a local folder.
    Backup {
        #[command(subcommand)]
        command: backup::Action,
    },
    #[command(hide = true)]
    StartupCheck,
    /// Open the app window, or bring the open one forward without restarting it.
    Gui {
        /// Created once the launcher is open. Used by `cl restart`.
        #[arg(long, hide = true)]
        ready_file: Option<std::path::PathBuf>,
        /// Keep the launcher attached to this terminal and print its log here.
        #[arg(long)]
        foreground: bool,
    },
    /// Close and reopen the Computer Link launcher.
    Restart,
    /// Build and install the newest Computer Link from GitHub, without opening the
    /// app window.
    Update {
        /// Rebuild and reinstall the GitHub commit even when this build already
        /// matches it.
        #[arg(long)]
        force: bool,
    },
    /// Let your other devices see and control this computer.
    Host {
        /// UDP port to listen on. Defaults to the port saved in settings (47820 unless
        /// changed).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        #[arg(long, hide = true)]
        managed: bool,
        /// Use this GStreamer encoder instead of picking one, e.g. x264enc.
        #[arg(long)]
        encoder: Option<String>,
    },
    /// Show and control another computer.
    Connect {
        /// Tailscale device name or IP.
        device: String,
        #[arg(long, value_enum, default_value_t = Profile::Work)]
        profile: Profile,
        /// Capture frame-rate preference. Auto keeps today's Game/hardware
        /// behavior; 60 always asks for 60; 120 asks for 120 when the decoder
        /// can (the host still clamps by path and mode).
        #[arg(long, value_enum, default_value_t = FpsPreference::Auto)]
        fps: FpsPreference,
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Use this GStreamer decoder instead of picking one, e.g. avdec_h264.
        #[arg(long)]
        decoder: Option<String>,
        /// Watch without keyboard input, mouse input or clipboard sync.
        #[arg(long)]
        view_only: bool,
        /// Share this computer's default microphone with the host (Ctrl+Alt+I toggles).
        #[arg(long, conflicts_with = "view_only")]
        mic: bool,
        /// Start the session window in borderless fullscreen (default in Game mode).
        #[arg(long, conflicts_with = "windowed")]
        fullscreen: bool,
        /// Keep the session window in a regular window (overrides Game mode's fullscreen default).
        #[arg(long, conflicts_with = "fullscreen")]
        windowed: bool,
        /// How far Contrast and Color push the picture. Subtle is a small lift;
        /// Strong is a larger one.
        #[arg(long, value_enum, default_value = "subtle")]
        picture: media::PictureStrength,
        /// Leave contrast at the decoded picture.
        #[arg(long)]
        no_contrast: bool,
        /// Leave color (saturation) at the decoded picture.
        #[arg(long)]
        no_color: bool,
        /// Capture this monitor when the host has several. 0 is the first one
        /// it reports. Omit it to capture the whole desktop on Linux, or the
        /// host's default monitor on Windows and macOS.
        #[arg(long)]
        monitor: Option<u32>,
        /// How to reach the host: over a shared LAN/Wi-Fi when possible,
        /// otherwise Tailscale (auto, the default), LAN only, or Tailscale only.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
        /// When Alt+Tab, the Windows key and Cmd+Tab go to the other computer
        /// instead of this one: only in fullscreen (the default), whenever the
        /// session window is in front, or never. Ctrl+Alt+K switches it during
        /// a session.
        #[arg(long, value_enum, default_value_t = client::SystemKeys::Fullscreen)]
        system_keys: client::SystemKeys,
    },
    /// Find the local performance log or configure central collection.
    Performance {
        #[command(subcommand)]
        command: Option<performance::Command>,
    },
    /// Manage per-device approval and trusted devices for this host.
    Trust {
        #[command(subcommand)]
        command: Option<trust::Command>,
    },
    /// Send files or folders to another computer, over Tailscale by default.
    Send {
        /// Tailscale device name or IP.
        device: String,
        /// Files or folders to send.
        #[arg(required = true)]
        files: Vec<std::path::PathBuf>,
        /// Folder on the host to save into, which must exist. `~` and relative
        /// paths start at the host's home folder. Without it, the host's
        /// received-files folder (Downloads unless changed) is used.
        #[arg(long, value_name = "FOLDER")]
        to: Option<String>,
        /// Require strict verification that the destination is byte-for-byte
        /// identical to the original (fails if the host is too old to verify
        /// or if a destination folder has extra items not in the original).
        #[arg(long)]
        verify: bool,
        /// Replace an existing file with the same name at the destination
        /// instead of saving a numbered copy.
        #[arg(long)]
        replace: bool,
        /// How to reach the host: over a shared LAN/Wi-Fi when possible,
        /// otherwise Tailscale (auto, the default), LAN only, or Tailscale only.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
        /// Optional transfer speed limit in MB/s (unlimited when omitted or 0).
        #[arg(long, value_name = "MB/S")]
        limit: Option<f64>,
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Get files or folders from another computer, over your LAN when both are on it.
    Get {
        /// Tailscale device name or IP.
        device: String,
        /// Files or folders on the other computer. `~` and relative paths start
        /// at its home folder.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Folder on this computer to save into, which must exist. Without it,
        /// your received-files folder (Downloads unless changed) is used.
        #[arg(long, value_name = "FOLDER")]
        to: Option<std::path::PathBuf>,
        /// Replace an existing file with the same name at the destination
        /// instead of saving a numbered copy.
        #[arg(long)]
        replace: bool,
        /// How to reach the host: over a shared LAN/Wi-Fi when possible,
        /// otherwise Tailscale (auto, the default), LAN only, or Tailscale only.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
        /// Optional transfer speed limit in MB/s (unlimited when omitted or 0).
        #[arg(long, value_name = "MB/S")]
        limit: Option<f64>,
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Mirror a folder to or from another computer, copying only what changed.
    ///
    /// The destination ends up with the source's files: new and changed ones
    /// are copied and replace what is there, and with --delete, files the
    /// source doesn't have are removed. Changes made only at the destination
    /// are overwritten; sync never copies them back.
    Sync {
        /// Tailscale device name or IP.
        device: String,
        /// Folder on this computer.
        local: std::path::PathBuf,
        /// Folder on the other computer. `~` and relative paths start at its
        /// home folder. The folder it is in must exist; the folder itself is
        /// created when missing. Without it, a push goes to a folder named
        /// like LOCAL in its received-files folder.
        remote: Option<String>,
        /// Copy from the other computer into LOCAL instead.
        #[arg(long)]
        pull: bool,
        /// Also delete what the source doesn't have from the destination.
        #[arg(long)]
        delete: bool,
        /// Hash-check a push and resend mismatches (alias: --checksum). Use backup compare for read-only checks.
        #[arg(long, alias = "checksum", conflicts_with_all = ["pull", "dry_run"])]
        verify: bool,
        /// Stamp copied files on the destination with current time so incremental remote builds always rebuild changed sources.
        #[arg(long, conflicts_with_all = ["pull", "dry_run"])]
        fresh_mtime: bool,
        /// Optional remote wall-clock timestamp (ms since epoch) used as a floor with --fresh-mtime.
        #[arg(long, hide = true, conflicts_with_all = ["pull", "dry_run"])]
        remote_now_ms: Option<i64>,
        /// Keep running, and sync again whenever the source changes.
        #[arg(long)]
        watch: bool,
        /// List what would change, and change nothing.
        #[arg(long, short = 'n', conflicts_with = "watch")]
        dry_run: bool,
        /// Leave out files and folders with this name, on both sides. `*` and
        /// `?` are wildcards. Repeat it for more names.
        #[arg(long, value_name = "NAME")]
        exclude: Vec<String>,
        /// How to reach the host: over a shared LAN/Wi-Fi when possible,
        /// otherwise Tailscale (auto, the default), LAN only, or Tailscale only.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Sleep, wake, restart or shut down a computer.
    Power {
        #[command(subcommand)]
        action: power::Command,
    },
    /// List monitors and arrange Choose Monitor topology.
    Monitors {
        #[command(subcommand)]
        command: monitors::Command,
    },
    /// Run the phone power service independently of desktop hosting.
    PowerAgent {
        /// TCP port to serve phones on. Defaults to the port saved in settings (47820
        /// unless changed).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Request Windows sleep in a child process with its own privilege token.
    #[cfg(windows)]
    #[command(hide = true)]
    WindowsSuspend,
    /// Serve Computer Link's tools to coding agents such as Claude Code and Codex, as an
    /// MCP server on stdin and stdout. `cl config` registers it with both.
    Mcp {
        #[command(subcommand)]
        command: Option<mcp::Subcommand>,
    },
    /// Choose which apps on this computer coding agents may see and operate.
    ComputerUse {
        #[command(subcommand)]
        action: Option<computer_use::Action>,
    },
    /// List your Tailscale devices and which ones are hosting.
    Devices {
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Print JSON instead of a table, for scripts and agents.
        #[arg(long)]
        json: bool,
    },
    /// Run a command on another computer over SSH and show its output.
    ///
    /// Put options before the device: everything after it is the command.
    /// Ends with the command's exit code.
    Run {
        /// Your account's name on the other computer. Defaults to the one saved
        /// in the launcher's Terminal, or else your SSH configuration.
        #[arg(long, short)]
        user: Option<String>,
        /// SSH port. Defaults to your SSH configuration (normally 22).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Which network to use: auto (direct LAN when reachable, else Tailscale), lan, or tailscale.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
        /// Shell to run the command with on the other computer: powershell, cmd,
        /// bash or sh. With powershell, quotes and pipes in the command arrive
        /// unchanged. Defaults to that computer's own.
        #[arg(long)]
        shell: Option<String>,
        /// Folder on the other computer to run the command in.
        #[arg(long)]
        cwd: Option<String>,
        /// Run this local script (.ps1, .sh or .bash) there instead of a command.
        #[arg(long, value_name = "FILE", conflicts_with = "command")]
        script: Option<std::path::PathBuf>,
        /// Tailscale device name or IP.
        device: String,
        /// The command, in the other computer's shell syntax.
        #[arg(
            required_unless_present = "script",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        command: Vec<String>,
    },
    /// Parallelize commands, item fan-outs, and DAG pipelines across your computers.
    Pool {
        #[command(subcommand)]
        command: pool::PoolCommand,
    },
    /// Fan out a command over items, files, globs, or numeric ranges across your computers.
    Map(pool::PoolMapArgs),
    /// Execute a multi-stage parallel DAG pipeline JSON across your computers.
    Pipeline(pool::PoolPipelineArgs),
    /// Stage this executable and the GStreamer plugins used on this machine.
    BundlePlugins { directory: std::path::PathBuf },
    /// Print available local GStreamer codecs as JSON for the launcher GUI, so
    /// the launcher does not keep GStreamer loaded in memory.
    #[command(hide = true)]
    ProbeCodecs,
    /// Check everything Computer Link needs on this computer and set up what is missing.
    Config {
        /// Only report. Change nothing.
        #[arg(long, conflicts_with = "yes")]
        check: bool,
        /// Make system changes, such as installing packages, without asking.
        #[arg(long, short)]
        yes: bool,
        /// Leave a running background host alone, even when it runs an older
        /// version. Restarting it would end its sessions.
        #[arg(long)]
        keep_host: bool,
        /// Chrome user data directory, when Chrome doesn't use the default.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, value_name = "DIR")]
        chrome_user_data_dir: Option<std::path::PathBuf>,
    },
    /// Stop hosting and remove what `cl config` set up for this account.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Uninstall {
        /// Remove system settings, such as firewall rules, without asking.
        #[arg(long, short)]
        yes: bool,
        /// Chrome user data directory, when Chrome doesn't use the default.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[arg(long, value_name = "DIR")]
        chrome_user_data_dir: Option<std::path::PathBuf>,
    },
    /// Asks for a password in a window and prints it, for `sudo` when the
    /// app runs setup (SUDO_ASKPASS).
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Askpass { prompt: Option<String> },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[command(hide = true)]
    ChromeNative { origin: String },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[command(hide = true)]
    ChromeLaunch {
        address: std::net::Ipv4Addr,
        port: std::num::NonZeroU16,
        #[arg(long)]
        view_only: bool,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[command(hide = true)]
    BackgroundHost {
        #[arg(long)]
        login: bool,
    },
}

/// Runs the command line.
pub fn main() {
    #[cfg(windows)]
    keep_std_handles();
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("computer_link=info"),
    )
    .format_target(false)
    .init();
    if let Err(e) = entry() {
        eprintln!("[cl ERROR] {e:#}");
        std::process::exit(1);
    }
}

/// Stops long-lived programs this one starts from inheriting its output.
/// Windows hands a child every inheritable handle, even when the child's own
/// streams are null, so a service started by `cl config` held the pipe the
/// launcher read setup through and the launcher waited forever. Children that
/// are meant to share the output still do: `Stdio::inherit` copies the handle.
#[cfg(windows)]
fn keep_std_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: both calls accept any value; a missing handle just fails.
        unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
    }
}

fn entry() -> Result<()> {
    #[cfg(windows)]
    if let Some(origin) = std::env::args_os().nth(1)
        && let Some(origin) = origin
            .to_str()
            .filter(|s| s.starts_with("chrome-extension://"))
    {
        return chrome::run(origin);
    }
    run(Cli::parse())
}

fn run(cli: Cli) -> Result<()> {
    #[cfg(target_os = "linux")]
    if cli.command.is_none() && !gui::display_configured() {
        eprintln!(
            "No graphical session found. These Computer Link commands are available in this terminal."
        );
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    let Some(command) = cli.command else {
        return open_from_terminal(cli.skip_checks);
    };
    let event = history::Operation::for_command(&command);
    let result = dispatch(command);
    if let Some(event) = event {
        event.finish(result.is_ok());
    }
    result
}

fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::BundlePlugins { directory } => media::bundle::stage(&directory),
        Command::ProbeCodecs => {
            let caps = media::Capabilities::detect()?;
            println!("{}", serde_json::to_string(&caps)?);
            Ok(())
        }
        Command::StartupCheck => maintenance::startup_check(),
        Command::Health { retry, port } => {
            single_thread_runtime()?.block_on(maintenance::health(retry, port))
        }
        Command::Benchmark => benchmark::run(),
        Command::Diagnose { device, port } => {
            single_thread_runtime()?.block_on(maintenance::diagnose(device, port))
        }
        Command::History { query } => history::show(query.as_deref()),
        Command::Backup { command } => command.run(),
        Command::Gui {
            ready_file: None,
            foreground: false,
        } if launcher::in_terminal() => launcher::open_detached(),
        Command::Gui { ready_file, .. } => launcher::open(ready_file),
        Command::Restart => launcher::restart(),
        Command::Update { force } => update::now(force),
        Command::Host {
            port,
            encoder,
            managed,
        } => {
            let settings = settings::Settings::read()?;
            let port = port.unwrap_or(settings.port);
            let encoder = encoder.or_else(|| {
                (!settings.encoder.trim().is_empty()).then(|| settings.encoder.trim().to_string())
            });
            if managed {
                log::debug!("starting managed host");
            }
            let runtime = host_runtime()?;
            let result = runtime.block_on(host::run(host::Options {
                port,
                encoder,
                managed,
            }));
            let code = match result {
                Ok(host::Exit::Stopped) => 0,
                Ok(host::Exit::Updated) => host::EXIT_UPDATED,
                Err(e) => {
                    eprintln!("[cl ERROR] {e:#}");
                    1
                }
            };
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                std::process::exit(code);
            });
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            std::process::exit(code);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::Config {
            check,
            yes,
            keep_host,
            chrome_user_data_dir,
        } => single_thread_runtime()?.block_on(config::run(config::Options {
            check_only: check,
            yes,
            keep_host,
            chrome_user_data_dir,
        })),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Command::Config {
            check,
            yes,
            keep_host,
        } => single_thread_runtime()?.block_on(config::run(config::Options {
            check_only: check,
            yes,
            keep_host,
        })),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::Uninstall {
            // Nothing it removes on Linux or macOS needs asking.
            yes: _,
            chrome_user_data_dir,
        } => single_thread_runtime()?.block_on(config::uninstall(chrome_user_data_dir)),
        #[cfg(windows)]
        Command::Uninstall { yes } => config::uninstall(yes),
        #[cfg(target_os = "linux")]
        Command::Askpass { prompt } => gui::askpass(prompt.as_deref().unwrap_or_default()),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::ChromeNative { origin } => chrome::run(&origin),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        Command::ChromeLaunch {
            address,
            port,
            view_only,
        } => gui::run(gui::Launch {
            address: address.to_string(),
            port: port.get(),
            view_only,
        }),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::BackgroundHost { login } => {
            single_thread_runtime()?.block_on(hosting::supervise(login))
        }
        #[cfg(windows)]
        Command::BackgroundHost { login } => {
            // Startup runs Computer Link with a console window. The tray icon replaces
            // it, and the log goes to host.log.
            hosting::detach_console();
            log::info!("background host starting");
            single_thread_runtime()?.block_on(hosting::supervise(login))
        }
        Command::Connect {
            device,
            profile,
            fps,
            port,
            decoder,
            view_only,
            mic,
            fullscreen,
            windowed,
            picture,
            no_contrast,
            no_color,
            via,
            monitor,
            system_keys,
        } => client::run(client::Options {
            device,
            port,
            profile,
            fps,
            decoder,
            view_only,
            mic,
            fullscreen: client::default_fullscreen(profile, fullscreen, windowed),
            route: via,
            picture: media::Picture {
                contrast: !no_contrast,
                color: !no_color,
                strength: picture,
            },
            monitor,
            system_keys,
        }),
        Command::Performance { command } => performance::configure(command),
        Command::Send {
            device,
            files,
            to,
            verify,
            replace,
            via,
            limit,
            port,
        } => {
            let bps = match limit {
                Some(mbps) => transfer::parse_speed_limit_mbps(mbps)?,
                None => None,
            };
            transfer::set_speed_limit_bytes_per_sec(bps);
            transfer::run(device, port, files, to, via, verify, replace)
        }
        Command::Get {
            device,
            paths,
            to,
            replace,
            via,
            limit,
            port,
        } => {
            let bps = match limit {
                Some(mbps) => transfer::parse_speed_limit_mbps(mbps)?,
                None => None,
            };
            transfer::set_speed_limit_bytes_per_sec(bps);
            transfer::run_get(device, port, paths, to, via, replace)
        }
        Command::Sync {
            device,
            local,
            remote,
            pull,
            delete,
            verify,
            fresh_mtime,
            remote_now_ms,
            watch,
            dry_run,
            exclude,
            via,
            port,
        } => {
            let job = sync::Job {
                delete,
                verify,
                fresh_mtime,
                remote_now_ms,
                dry_run,
                exclude,
                ..Default::default()
            };
            let options =
                sync::Options::new(device, port, via, &local, remote.as_deref(), pull, job)?;
            sync::run(options, watch)
        }
        Command::Power { action } => single_thread_runtime()?.block_on(action.run()),
        Command::Monitors { command } => single_thread_runtime()?.block_on(command.run()),
        Command::Trust { command } => single_thread_runtime()?.block_on(trust::run_cli(command)),
        Command::PowerAgent { port, background } => {
            #[cfg(windows)]
            if background {
                hosting::detach_console();
            }
            #[cfg(target_os = "linux")]
            if background {
                hosting::log_power_agent();
            }
            #[cfg(not(any(windows, target_os = "linux")))]
            let _ = background;
            single_thread_runtime()?.block_on(phone::run(port))
        }
        #[cfg(windows)]
        Command::WindowsSuspend => power::suspend_windows(),
        Command::Mcp { command } => mcp::main(command),
        Command::ComputerUse { action } => computer_use::main(action),
        Command::Devices { port, json } => single_thread_runtime()?.block_on(devices(port, json)),
        Command::Run {
            user,
            port,
            via,
            shell,
            cwd,
            script,
            device,
            command,
        } => {
            let code = single_thread_runtime()?.block_on(mcp::ssh::run_in_terminal(
                &device,
                command.join(" "),
                mcp::ssh::RunOptions {
                    user,
                    port,
                    via,
                    cwd,
                    shell,
                    script_file: script,
                },
            ))?;
            std::process::exit(code)
        }
        Command::Pool { command } => {
            let code = compact_runtime(2)?.block_on(pool::main(command))?;
            std::process::exit(code)
        }
        Command::Map(args) => {
            let code = compact_runtime(2)?.block_on(pool::cmd_map(args))?;
            std::process::exit(code)
        }
        Command::Pipeline(args) => {
            let code = compact_runtime(2)?.block_on(pool::cmd_pipeline(args))?;
            std::process::exit(code)
        }
    }
}

/// A plain `cl`: updates and sets up Computer Link when run in a terminal,
/// then opens the launcher detached from the terminal, restarting it if it is
/// already open and idle. When an update was installed, the new version does
/// this instead. Without a terminal it only opens or focuses the launcher.
fn open_from_terminal(skip_checks: bool) -> Result<()> {
    if !skip_checks && let Some(exe) = update::on_launch() {
        // This program's file was replaced, so it can't open a working
        // launcher itself.
        return update::relaunch(&exe);
    }
    if launcher::in_terminal() {
        launcher::reopen_detached()
    } else {
        launcher::open(None)
    }
}

fn host_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    compact_runtime(2)
}

/// Single-threaded Tokio runtime for lightweight daemons (`background-host`,
/// `power-agent`) and short-lived CLI commands that do not need a worker pool.
pub(crate) fn single_thread_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .enable_all()
        .build()
}

/// Bounded multi-threaded Tokio runtime instead of `Runtime::new()`, which
/// spawns one worker thread per CPU core (12-16+ threads) even for I/O-bound
/// processes like the launcher GUI, file transfers, and sessions.
pub(crate) fn compact_runtime(workers: usize) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers.max(1))
        .max_blocking_threads(16)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .enable_all()
        .build()
}

async fn devices(port: u16, json: bool) -> Result<()> {
    let devices = client::survey(port).await?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&client::devices_json(devices))?
        );
        return Ok(());
    }
    println!("This computer runs {}", update::version_label());
    // Long Tailscale names would otherwise push their row out of line.
    let width = devices
        .iter()
        .map(|d| d.name.len())
        .max()
        .unwrap_or(0)
        .max(20);
    println!(
        "{:<width$} {:<8} {:<16} {:<16} {:<8} APP",
        "DEVICE", "OS", "ADDRESS", "PATH", "COMMIT"
    );
    for d in devices {
        println!(
            "{:<width$} {:<8} {:<16} {:<16} {:<8} {}",
            d.name,
            d.os,
            d.address.map(|ip| ip.to_string()).unwrap_or_default(),
            d.path,
            d.commit.as_deref().map(update::short).unwrap_or("-"),
            d.app.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_requires_opt_in_and_interactive_viewing() {
        let args = ["cl", "connect", "room-pc"];
        let parse =
            |extra: &[&str]| Cli::try_parse_from(args.into_iter().chain(extra.iter().copied()));
        assert!(matches!(
            parse(&[]).unwrap().command,
            Some(Command::Connect { mic: false, .. })
        ));
        assert!(matches!(
            parse(&["--mic"]).unwrap().command,
            Some(Command::Connect { mic: true, .. })
        ));
        assert!(parse(&["--mic", "--view-only"]).is_err());
    }

    #[test]
    fn connect_parses_fullscreen_and_windowed_flags() {
        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--profile", "game"]).unwrap();
        let Some(Command::Connect {
            profile,
            fullscreen,
            windowed,
            ..
        }) = cli.command
        else {
            panic!("expected connect command");
        };
        assert_eq!(profile, Profile::Game);
        assert!(!fullscreen);
        assert!(!windowed);
        assert!(client::default_fullscreen(profile, fullscreen, windowed));

        let cli = Cli::try_parse_from([
            "cl",
            "connect",
            "room-pc",
            "--profile",
            "game",
            "--windowed",
        ])
        .unwrap();
        let Some(Command::Connect {
            profile,
            fullscreen,
            windowed,
            ..
        }) = cli.command
        else {
            panic!("expected connect command");
        };
        assert!(!client::default_fullscreen(profile, fullscreen, windowed));

        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--fullscreen"]).unwrap();
        let Some(Command::Connect {
            profile,
            fullscreen,
            windowed,
            ..
        }) = cli.command
        else {
            panic!("expected connect command");
        };
        assert_eq!(profile, Profile::Work);
        assert!(client::default_fullscreen(profile, fullscreen, windowed));

        assert!(
            Cli::try_parse_from(["cl", "connect", "room-pc", "--fullscreen", "--windowed"])
                .is_err()
        );

        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--monitor", "1"]).unwrap();
        let Some(Command::Connect { monitor, .. }) = cli.command else {
            panic!("expected connect command");
        };
        assert_eq!(monitor, Some(1));
        let cli = Cli::try_parse_from(["cl", "connect", "room-pc"]).unwrap();
        let Some(Command::Connect { monitor, fps, .. }) = cli.command else {
            panic!("expected connect command");
        };
        assert_eq!(monitor, None);
        assert_eq!(fps, FpsPreference::Auto);

        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--fps", "60"]).unwrap();
        let Some(Command::Connect { fps, .. }) = cli.command else {
            panic!("expected connect command");
        };
        assert_eq!(fps, FpsPreference::Fps60);
        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--fps", "120"]).unwrap();
        let Some(Command::Connect { fps, .. }) = cli.command else {
            panic!("expected connect command");
        };
        assert_eq!(fps, FpsPreference::Fps120);
    }

    #[test]
    fn run_passes_the_commands_own_options_on() {
        let cli = Cli::try_parse_from([
            "cl", "run", "--user", "sam", "room-pc", "ls", "-la", "--user", "x",
        ])
        .unwrap();
        let Some(Command::Run {
            user,
            device,
            command,
            ..
        }) = cli.command
        else {
            panic!("expected run command");
        };
        assert_eq!(user.as_deref(), Some("sam"));
        assert_eq!(device, "room-pc");
        assert_eq!(command, ["ls", "-la", "--user", "x"]);
        assert!(Cli::try_parse_from(["cl", "run", "room-pc"]).is_err());
    }

    #[test]
    fn connect_sends_system_keys_only_in_fullscreen_by_default() {
        let system_keys_of = |args: &[&str]| {
            let mut argv = vec!["cl", "connect", "room-pc"];
            argv.extend_from_slice(args);
            match Cli::try_parse_from(argv).map(|cli| cli.command) {
                Ok(Some(Command::Connect { system_keys, .. })) => Ok(system_keys),
                Ok(_) => panic!("expected connect command"),
                Err(e) => Err(e),
            }
        };
        assert_eq!(system_keys_of(&[]).unwrap(), client::SystemKeys::Fullscreen);
        assert_eq!(
            system_keys_of(&["--system-keys", "always"]).unwrap(),
            client::SystemKeys::Always
        );
        assert_eq!(
            system_keys_of(&["--system-keys=never"]).unwrap(),
            client::SystemKeys::Never
        );
        assert!(system_keys_of(&["--system-keys", "sometimes"]).is_err());
    }

    #[test]
    fn connect_parses_picture_adjustments() {
        let cli = Cli::try_parse_from(["cl", "connect", "room-pc"]).unwrap();
        let Some(Command::Connect {
            picture,
            no_contrast,
            no_color,
            ..
        }) = cli.command
        else {
            panic!("expected connect command");
        };
        assert_eq!(picture, media::PictureStrength::Subtle);
        assert!(!no_contrast);
        assert!(!no_color);

        let cli = Cli::try_parse_from([
            "cl",
            "connect",
            "room-pc",
            "--no-contrast",
            "--no-color",
            "--picture",
            "strong",
        ])
        .unwrap();
        let Some(Command::Connect {
            picture,
            no_contrast,
            no_color,
            ..
        }) = cli.command
        else {
            panic!("expected connect command");
        };
        assert_eq!(picture, media::PictureStrength::Strong);
        assert!(no_contrast);
        assert!(no_color);

        let cli = Cli::try_parse_from(["cl", "connect", "room-pc", "--picture=strong"]).unwrap();
        let Some(Command::Connect { picture, .. }) = cli.command else {
            panic!("expected connect command");
        };
        assert_eq!(picture, media::PictureStrength::Strong);
        assert!(Cli::try_parse_from(["cl", "connect", "room-pc", "--picture", "vivid"]).is_err());
    }
}
