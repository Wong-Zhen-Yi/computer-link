#[cfg(any(target_os = "linux", windows))]
mod chrome;
mod client;
mod ethernet;
mod gui;
mod host;
mod hosting;
mod launcher;
mod library;
mod media;
mod net;
mod player;
mod profile;
mod proto;
mod settings;
mod tailnet;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
#[cfg(target_os = "linux")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};

use profile::Profile;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Remote desktop for your own devices over Tailscale or a direct Ethernet cable.
/// Run without a command to open the app window.
#[derive(Parser)]
#[command(version)]
struct Cli {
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
    },
    /// Close and reopen the ORD launcher.
    Restart,
    /// Let your other devices see and control this computer.
    Host {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        #[arg(long, hide = true)]
        managed: bool,
        /// Use this GStreamer encoder instead of picking one, e.g. x264enc.
        #[arg(long)]
        encoder: Option<String>,
        /// Also listen on this IPv4 link-local Ethernet address.
        #[arg(long, value_parser = ethernet::link_local)]
        ethernet: Option<std::net::Ipv4Addr>,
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
        /// Pair via Tailscale, then stream from this local Ethernet address.
        #[arg(long, value_parser = ethernet::link_local)]
        ethernet: Option<std::net::Ipv4Addr>,
    },
    /// List your Tailscale devices and which ones are hosting.
    Devices {
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Install a per-user copy and enable hosting at X11 sign-in.
    #[cfg(target_os = "linux")]
    Install,
    /// Stop hosting and remove the per-user installation and startup entry.
    #[cfg(target_os = "linux")]
    Uninstall,
    /// Register the ORD companion for the Chrome extension on this computer.
    #[cfg(any(target_os = "linux", windows))]
    Chrome {
        /// Chrome user data directory (the parent of the browser profiles).
        #[cfg(target_os = "linux")]
        #[arg(long)]
        user_data_dir: Option<std::path::PathBuf>,
        #[command(subcommand)]
        action: chrome::InstallAction,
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
    /// Show what this computer can do: Tailscale state, encoders and decoders.
    Check,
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
    match cli.command.unwrap_or(Command::Gui { ready_file: None }) {
        Command::Gui { ready_file } => launcher::open(ready_file),
        Command::Restart => launcher::restart(),
        Command::Host {
            port,
            encoder,
            managed,
            ethernet,
        } => {
            let settings = settings::Settings::read()?;
            let port = port.unwrap_or(settings.port);
            let encoder = encoder.or_else(|| {
                (!settings.encoder.trim().is_empty()).then(|| settings.encoder.trim().to_string())
            });
            if managed {
                log::debug!("starting managed host");
            }
            host_runtime()?.block_on(host::run(host::Options {
                port,
                encoder,
                ethernet,
            }))
        }
        #[cfg(target_os = "linux")]
        Command::Install => host_runtime()?.block_on(hosting::install()),
        #[cfg(target_os = "linux")]
        Command::Uninstall => host_runtime()?.block_on(hosting::uninstall()),
        #[cfg(target_os = "linux")]
        Command::Chrome {
            user_data_dir,
            action,
        } => chrome::setup(user_data_dir, action),
        #[cfg(windows)]
        Command::Chrome { action } => chrome::setup(action),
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
            ethernet,
        } => client::run(client::Options {
            device,
            port,
            profile,
            decoder,
            view_only,
            ethernet,
        }),
        Command::Devices { port } => tokio::runtime::Runtime::new()?.block_on(devices(port)),
        Command::Check => host_runtime()?.block_on(check()),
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
    let mut peers: Vec<_> = status.owned_peers().cloned().collect();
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

async fn check() -> Result<()> {
    match tailnet::status().await {
        Ok(s) => println!(
            "Tailscale: connected as {} ({})",
            s.self_node.short_name(),
            s.self_node
                .ipv4()
                .map(|i| i.to_string())
                .unwrap_or_default()
        ),
        Err(e) => println!("Tailscale: {e:#}"),
    }
    let capabilities = media::Capabilities::detect()?;
    println!(
        "H.264 encoders: {}",
        media::format_candidates(&capabilities.encoders)
    );
    println!(
        "H.264 decoders: {}",
        media::format_candidates(&capabilities.decoders)
    );
    println!(
        "Desktop audio capture: {}",
        if capabilities.desktop_audio {
            "supported"
        } else {
            "not on this OS yet"
        }
    );
    Ok(())
}
