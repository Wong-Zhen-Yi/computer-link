mod client;
mod gui;
mod host;
mod media;
mod net;
mod profile;
mod proto;
mod tailnet;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use profile::Profile;

/// Remote desktop for your own devices on one Tailscale tailnet.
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
    Gui,
    /// Let your other devices see and control this computer.
    Host {
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
        /// Use this GStreamer encoder instead of picking one, e.g. x264enc.
        #[arg(long)]
        encoder: Option<String>,
    },
    /// Show and control another computer.
    Connect {
        /// Device name as Tailscale shows it, or its Tailscale IP address.
        device: String,
        #[arg(long, value_enum, default_value_t = Profile::Work)]
        profile: Profile,
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
        /// Use this GStreamer decoder instead of picking one, e.g. avdec_h264.
        #[arg(long)]
        decoder: Option<String>,
        /// Watch only: send no keyboard or mouse input.
        #[arg(long)]
        view_only: bool,
    },
    /// List your Tailscale devices and which ones are hosting.
    Devices {
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
    },
    /// Show what this computer can do: Tailscale state, encoders and decoders.
    Check,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("ord=info"))
        .format_target(false)
        .init();
    if let Err(e) = run(Cli::parse()) {
        log::error!("{e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command.unwrap_or(Command::Gui) {
        Command::Gui => gui::run(),
        Command::Host { port, encoder } => {
            tokio::runtime::Runtime::new()?.block_on(host::run(host::Options { port, encoder }))
        }
        Command::Connect {
            device,
            profile,
            port,
            decoder,
            view_only,
        } => client::run(client::Options {
            device,
            port,
            profile,
            decoder,
            view_only,
        }),
        Command::Devices { port } => tokio::runtime::Runtime::new()?.block_on(devices(port)),
        Command::Check => check(),
    }
}

async fn devices(port: u16) -> Result<()> {
    let status = tokio::task::spawn_blocking(tailnet::status).await??;
    let me = status.self_node.user_id;
    let mut peers: Vec<_> = status
        .peers()
        .filter(|p| p.user_id == me && p.tags.as_ref().is_none_or(|t| t.is_empty()))
        .cloned()
        .collect();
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

fn check() -> Result<()> {
    match tailnet::status() {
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
    media::init()?;
    let list = |v: Vec<&str>| {
        if v.is_empty() {
            "none found".to_string()
        } else {
            v.join(", ")
        }
    };
    println!("H.264 encoders: {}", list(media::encoder_candidates()));
    println!("H.264 decoders: {}", list(media::decoder_candidates()));
    println!(
        "Desktop audio capture: {}",
        if media::host_audio(Profile::Work).is_some() {
            "supported"
        } else {
            "not on this OS yet"
        }
    );
    Ok(())
}
