#[cfg(any(target_os = "linux", windows))]
mod chrome;
mod client;
mod config;
mod gui;
mod host;
mod hosting;
mod lan;
mod launcher;
mod library;
mod media;
mod net;
mod player;
mod profile;
mod proto;
mod settings;
mod tailnet;
mod terminal;
mod transfer;
mod update;
mod web;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
#[cfg(target_os = "linux")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};

use profile::Profile;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Remote desktop for your own devices over Tailscale or your LAN.
/// Run without a command to update ORD, check its dependencies and open the
/// app window.
#[derive(Parser)]
#[command(version = env!("ORD_VERSION"))]
struct Cli {
    /// Open the app window without checking for updates and dependencies
    /// first. Setting ORD_SKIP_CHECKS=1 does the same.
    #[arg(long)]
    skip_checks: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the app window (the default).
    Gui {
        /// Created once the launcher is open. Used by `ord restart`.
        #[arg(long, hide = true)]
        ready_file: Option<std::path::PathBuf>,
        /// Keep the launcher attached to this terminal and print its log here.
        #[arg(long)]
        foreground: bool,
    },
    /// Close and reopen the ORD launcher.
    Restart,
    /// Build and install the newest ORD from GitHub, without opening the
    /// app window.
    Update,
    /// Let your other devices see and control this computer.
    Host {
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
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Use this GStreamer decoder instead of picking one, e.g. avdec_h264.
        #[arg(long)]
        decoder: Option<String>,
        /// Watch only: send no keyboard or mouse input.
        #[arg(long)]
        view_only: bool,
        /// How to reach the host: over a shared LAN when possible (auto), the
        /// LAN only, or Tailscale only. Devices always pair over Tailscale.
        #[arg(long, value_enum, default_value_t = lan::Route::Auto)]
        via: lan::Route,
    },
    /// Send files to another computer's Downloads folder over Tailscale.
    Send {
        /// Tailscale device name or IP.
        device: String,
        /// Files to send. Folders aren't supported; archive them first.
        #[arg(required = true)]
        files: Vec<std::path::PathBuf>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// List your Tailscale devices and which ones are hosting.
    Devices {
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Check everything ORD needs on this computer and set up what is missing.
    Config {
        /// Only report. Change nothing.
        #[arg(long, conflicts_with = "yes")]
        check: bool,
        /// Make system changes, such as installing packages, without asking.
        #[arg(long, short)]
        yes: bool,
        /// Chrome user data directory, when Chrome doesn't use the default.
        #[cfg(target_os = "linux")]
        #[arg(long, value_name = "DIR")]
        chrome_user_data_dir: Option<std::path::PathBuf>,
    },
    /// Stop hosting and remove what `ord config` set up for this account.
    #[cfg(any(target_os = "linux", windows))]
    Uninstall {
        /// Chrome user data directory, when Chrome doesn't use the default.
        #[cfg(target_os = "linux")]
        #[arg(long, value_name = "DIR")]
        chrome_user_data_dir: Option<std::path::PathBuf>,
    },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ChromeNative { origin: String },
    #[cfg(any(target_os = "linux", windows))]
    #[command(hide = true)]
    ChromeLaunch {
        address: std::net::Ipv4Addr,
        port: std::num::NonZeroU16,
        #[arg(long, conflicts_with = "view_only")]
        video: bool,
        #[arg(long)]
        view_only: bool,
    },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    BackgroundHost {
        #[arg(long)]
        login: bool,
    },
    #[command(hide = true)]
    Play {
        device: String,
        port: u16,
        path: String,
    },
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("ord=info"))
        .format_target(false)
        .init();
    if let Err(e) = entry() {
        log::error!("{e:#}");
        std::process::exit(1);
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
        eprintln!("No graphical session found. These ORD commands are available in this terminal.");
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    let Some(command) = cli.command else {
        return open_from_terminal(cli.skip_checks);
    };
    match command {
        Command::Gui {
            ready_file: None,
            foreground: false,
        } if launcher::in_terminal() => launcher::open_detached(),
        Command::Gui { ready_file, .. } => launcher::open(ready_file),
        Command::Restart => launcher::restart(),
        Command::Update => update::now(),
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
            host_runtime()?.block_on(host::run(host::Options { port, encoder }))
        }
        #[cfg(target_os = "linux")]
        Command::Config {
            check,
            yes,
            chrome_user_data_dir,
        } => host_runtime()?.block_on(config::run(config::Options {
            check_only: check,
            yes,
            chrome_user_data_dir,
        })),
        #[cfg(not(target_os = "linux"))]
        Command::Config { check, yes } => host_runtime()?.block_on(config::run(config::Options {
            check_only: check,
            yes,
        })),
        #[cfg(target_os = "linux")]
        Command::Uninstall {
            chrome_user_data_dir,
        } => host_runtime()?.block_on(config::uninstall(chrome_user_data_dir)),
        #[cfg(windows)]
        Command::Uninstall {} => config::uninstall(),
        #[cfg(target_os = "linux")]
        Command::ChromeNative { origin } => chrome::run(&origin),
        #[cfg(any(target_os = "linux", windows))]
        Command::ChromeLaunch {
            address,
            port,
            video,
            view_only,
        } => gui::run(gui::Launch {
            address: address.to_string(),
            port: port.get(),
            video,
            view_only,
        }),
        #[cfg(target_os = "linux")]
        Command::BackgroundHost { login } => host_runtime()?.block_on(hosting::supervise(login)),
        Command::Play { device, port, path } => {
            player::run(device, port, serde_json::from_str(&path)?)
        }
        Command::Connect {
            device,
            profile,
            port,
            decoder,
            view_only,
            via,
        } => client::run(client::Options {
            device,
            port,
            profile,
            decoder,
            view_only,
            route: via,
        }),
        Command::Send {
            device,
            files,
            port,
        } => transfer::run(device, port, files),
        Command::Devices { port } => tokio::runtime::Runtime::new()?.block_on(devices(port)),
    }
}

/// A plain `ord`: updates ORD and checks its dependencies when run in a
/// terminal, then opens the launcher, detached from a terminal. When an
/// update was installed, the new version opens the launcher instead.
fn open_from_terminal(skip_checks: bool) -> Result<()> {
    if !skip_checks && let Some(exe) = update::on_launch() {
        // This program's file was replaced, so it can't open a working
        // launcher itself.
        return update::relaunch(&exe);
    }
    if launcher::in_terminal() {
        launcher::open_detached()
    } else {
        launcher::open(None)
    }
}

fn host_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

async fn devices(port: u16) -> Result<()> {
    let status = tailnet::status().await?;
    let mut peers: Vec<_> = status.hosts().cloned().collect();
    peers.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.short_name().cmp(b.short_name()))
    });

    let endpoint = net::client()?;
    let probes = peers.iter().map(|p| {
        let endpoint = endpoint.clone();
        let addr = p
            .ipv4()
            .filter(|_| p.online)
            .map(|ip| SocketAddr::new(ip, port));
        async move {
            let addr = addr?;
            Some(
                match tokio::time::timeout(Duration::from_secs(3), client::probe(&endpoint, addr))
                    .await
                {
                    Ok(Ok(info)) if info.busy => "hosting, in a session".to_string(),
                    Ok(Ok(_)) => "hosting, ready".to_string(),
                    Ok(Err(e)) => format!("not hosting ({e})"),
                    Err(_) => "not hosting".to_string(),
                },
            )
        }
    });
    let results = futures_join(probes).await;

    println!(
        "{:<20} {:<8} {:<16} {:<16} APP",
        "DEVICE", "OS", "ADDRESS", "PATH"
    );
    for (p, app) in peers.iter().zip(results) {
        let addr = p.ipv4().map(|ip| ip.to_string()).unwrap_or_default();
        let path = if p.online {
            p.path().to_string()
        } else {
            "offline".to_string()
        };
        println!(
            "{:<20} {:<8} {:<16} {:<16} {}",
            p.short_name(),
            p.os,
            addr,
            path,
            app.unwrap_or_default()
        );
    }
    endpoint.wait_idle().await;
    Ok(())
}

async fn futures_join<F: std::future::Future + Send + 'static>(
    futs: impl Iterator<Item = F>,
) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.expect("probe task panicked"));
    }
    out
}
