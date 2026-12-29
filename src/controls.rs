//! Launcher operations shared by terminal users and MCP clients.
use crate::{
    activity, agents, clipboard, display_topology, fans, gui, host, hosting, lan::Route, load, mcp,
    phone, preview, proto, routes, settings::Settings, transfer,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use std::path::PathBuf;

#[derive(Args)]
pub struct Link {
    #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
    #[arg(long, value_enum, default_value_t = Route::Auto)]
    via: Route,
}

#[derive(Args)]
pub struct Target {
    /// Omit for this computer.
    #[arg(long)]
    device: Option<String>,
    #[command(flatten)]
    link: Link,
}

#[derive(Subcommand)]
pub enum Command {
    /// Sample hardware, processes, jobs and fans as JSON.
    Activity {
        #[command(flatten)]
        target: Target,
    },
    /// Stop a process after checking both its PID and name.
    StopProcess {
        pid: u32,
        name: String,
        #[command(flatten)]
        target: Target,
    },
    /// Set one fan (or all with --all) to auto or a percentage.
    Fan {
        speed: String,
        #[arg(long, required_unless_present = "all")]
        id: Option<String>,
        #[arg(long, conflicts_with = "id")]
        all: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Save one host screen preview as JPEG.
    Preview {
        device: String,
        output: PathBuf,
        /// Keep replacing the same JPEG when the screen changes.
        #[arg(long)]
        watch: bool,
        #[arg(long)]
        monitor: Option<u32>,
        #[arg(long,default_value_t=1280,value_parser=clap::value_parser!(u32).range(320..=2560))]
        width: u32,
        #[command(flatten)]
        link: Link,
    },
    /// Read, write or send plain text. Set and send read standard input.
    Clipboard {
        #[command(subcommand)]
        action: Clipboard,
    },
    /// List files, folders and timestamps locally or on a host.
    Files {
        path: Option<String>,
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Show live transfers on the local host.
    Transfers,
    /// List saved routes or set a device's preferred route.
    Routes {
        device: Option<String>,
        #[arg(value_enum, requires = "device")]
        via: Option<Route>,
    },
    /// Query or change a hosting device's display layout.
    ///
    /// Omit the command to list monitors, paths, modes and presets as JSON.
    /// Pass one JSON argument such as '{"Preset":{"name":"Desk"}}',
    /// '{"Selection":{"paths":["A","B"]}}' or
    /// '{"Arrange":{"positions":[{"path":"A","x":0,"y":0}]}}'.
    /// Use cl monitors keep DEVICE or cl monitors revert DEVICE before timeout.
    Layout {
        device: String,
        #[arg(default_value = "\"State\"")]
        command: String,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Start or stop hosting, manage login startup, or disconnect a viewer.
    Hosting {
        #[command(subcommand)]
        action: Hosting,
    },
    /// Show preferences or update individual fields.
    Settings {
        #[arg(long)]
        clipboard_sync: Option<bool>,
        #[arg(long)]
        auto_update: Option<bool>,
        #[arg(long)]
        received: Option<PathBuf>,
        #[arg(long)]
        encoder: Option<String>,
        #[arg(long,value_parser=clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
    },
    /// Manage the phone web panel and show its URL.
    Phone {
        #[arg(value_enum, default_value = "status")]
        action: Service,
    },
    /// Show or change Tailscale preferences.
    Tailscale {
        #[command(subcommand)]
        action: gui::tailscale::Cli,
    },
    /// List Ethernet ports or enable/disable internet sharing on one.
    Sharing {
        #[arg(requires = "enabled")]
        port: Option<String>,
        #[arg(requires = "port")]
        enabled: Option<bool>,
    },
    /// Manage the launcher's scheduled folder backups.
    Schedule {
        #[command(subcommand)]
        action: gui::backups::Schedule,
    },
    /// Show agent activity or manage an MCP registration.
    Agents {
        #[arg(value_enum)]
        agent: Option<agents::Agent>,
        #[arg(value_enum, requires = "agent")]
        action: Option<Registration>,
    },
    /// Launch a program on a hosting device with SSH fallback.
    Launch {
        device: String,
        program: String,
        #[arg(long)]
        user: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Open a host terminal or a local shell with --local. Send exit to finish.
    Terminal {
        #[arg(required_unless_present = "local")]
        device: Option<String>,
        #[arg(long,conflicts_with_all=["device","ssh_fallback","via","port"])]
        local: bool,
        #[command(flatten)]
        link: Link,
        #[arg(long)]
        ssh_fallback: bool,
    },
}

#[derive(Subcommand)]
pub enum Clipboard {
    Get,
    Set,
    Send {
        device: String,
        #[command(flatten)]
        link: Link,
    },
}
#[derive(Subcommand)]
pub enum Hosting {
    Status,
    Start {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    Stop {
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    Disconnect {
        device: String,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    Autostart {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
}
#[derive(ValueEnum, Clone, Copy)]
pub enum Service {
    Status,
    Start,
    Stop,
}
#[derive(ValueEnum, Clone, Copy)]
pub enum Registration {
    Status,
    Register,
    Unregister,
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let result = match self {
            Self::Activity {
                target: Target { device, link },
            } => {
                let (name, sample) =
                    load::read_once(device.as_deref(), link.port, link.via).await?;
                load::reading_to_json(&name, &sample)
            }
            Self::StopProcess {
                pid,
                name,
                target: Target { device, link },
            } => {
                match device {
                    Some(d) => activity::request(&d, link.port, link.via, pid, name).await?,
                    None => activity::stop(pid, &name)?,
                }
                json!({"requested":pid})
            }
            Self::Fan {
                speed,
                id,
                target: Target { device, link },
                ..
            } => {
                let speed = if speed == "auto" {
                    proto::FanTarget::Auto
                } else {
                    let pct = speed.parse::<u8>().context("expected auto or 0-100")?;
                    ensure!(pct <= 100, "expected auto or 0-100");
                    proto::FanTarget::Percent(pct)
                };
                let state = match device {
                    Some(d) => fans::request(&d, link.port, link.via, id, speed).await?,
                    None => fans::set(id.as_deref(), speed)?,
                };
                json!(state)
            }
            Self::Preview {
                device,
                output,
                watch,
                monitor,
                width,
                link,
            } => {
                if watch {
                    return preview::watch_file(
                        &device, link.port, link.via, monitor, width, &output,
                    )
                    .await;
                }
                let bytes =
                    preview::capture_frame(&device, link.port, link.via, monitor, width).await?;
                crate::settings::atomic_write(&output, |file| {
                    use std::io::Write;
                    Ok(file.write_all(&bytes)?)
                })?;
                json!({"jpeg":output})
            }
            Self::Clipboard { action } => {
                use std::io::Read;
                if matches!(action, Clipboard::Get) {
                    print!("{}", clipboard::get_local()?);
                    return Ok(());
                }
                let mut text = String::new();
                std::io::stdin()
                    .take(clipboard::MAX_TEXT as u64 + 1)
                    .read_to_string(&mut text)?;
                ensure!(
                    text.len() <= clipboard::MAX_TEXT,
                    "clipboard text is too large"
                );
                match action {
                    Clipboard::Set => clipboard::set_local(&text)?,
                    Clipboard::Send { device, link } => {
                        host::clipboard::send_to_device(&device, link.port, link.via, text).await?
                    }
                    Clipboard::Get => unreachable!(),
                }
                return Ok(());
            }
            Self::Files { device, path, port } => {
                let (folders, files, dates) = match device {
                    Some(d) => transfer::remote_dir_with_dates(&d, port, path).await?,
                    None => transfer::list_dir(path.as_deref())?,
                };
                json!({"folders":folders,"files":files,"dates":dates})
            }
            Self::Transfers => json!(hosting::transfers().await?),
            Self::Routes { device, via } => match (device, via) {
                (Some(d), Some(v)) => json!(routes::choose(&d, v)?),
                (Some(d), None) => json!(routes::get(&d)),
                _ => json!(routes::list()),
            },
            Self::Layout {
                device,
                command,
                port,
            } => {
                let action = serde_json::from_str(&command)?;
                json!(display_topology::request(Some(&device), port, action).await?)
            }
            Self::Hosting { action } => match action {
                Hosting::Start {
                    device: Some(d),
                    port,
                } => json!(hosting::request_remote(&d, port, true).await?),
                Hosting::Stop {
                    device: Some(d),
                    port,
                } => json!(hosting::request_remote(&d, port, false).await?),
                Hosting::Disconnect { device, port } => {
                    json!({"disconnected":hosting::end_remote_session(&device,port).await?})
                }
                action => {
                    match action {
                        Hosting::Start { .. } => hosting::start_and_wait_ready().await?,
                        Hosting::Stop { .. } => hosting::stop().await?,
                        Hosting::Autostart { enabled } => hosting::set_autostart(enabled).await?,
                        _ => {}
                    }
                    json!({"state":hosting::status().await?,"autostart":Settings::read()?.autostart})
                }
            },
            Self::Settings {
                clipboard_sync,
                auto_update,
                received,
                encoder,
                port,
            } => {
                let settings = if clipboard_sync.is_none()
                    && auto_update.is_none()
                    && received.is_none()
                    && encoder.is_none()
                    && port.is_none()
                {
                    Settings::read()?
                } else {
                    Settings::update(|s| {
                        if let Some(v) = clipboard_sync {
                            s.clipboard_sync = v;
                        }
                        if let Some(v) = auto_update {
                            s.auto_update = v;
                        }
                        if let Some(v) = received {
                            s.received = Some(v.canonicalize()?);
                            ensure!(v.is_dir(), "expected a folder");
                        }
                        if let Some(v) = encoder {
                            s.encoder = v;
                        }
                        if let Some(v) = port {
                            s.port = v;
                        }
                        Ok(())
                    })?
                };
                json!(settings)
            }
            Self::Phone { action } => {
                if !matches!(action, Service::Status) {
                    let on = matches!(action, Service::Start);
                    if on {
                        phone::start(&std::env::current_exe()?)?
                    } else {
                        hosting::stop_power_agent_blocking()?
                    }
                    Settings::update(|s| {
                        s.power_agent = on;
                        Ok(())
                    })?;
                }
                let status = phone::read_status();
                json!({
                    "enabled": Settings::read()?.power_agent,
                    "running": hosting::power_agent_running()?,
                    "url": status.as_ref().map(|s|phone::panel_url(s.address)),
                    "status": status,
                })
            }
            Self::Tailscale { action } => action.run().await?,
            Self::Sharing { port, enabled } => {
                #[cfg(any(target_os = "linux", windows))]
                {
                    gui::internet_sharing::cli(port.zip(enabled))?
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                {
                    let _ = (port, enabled);
                    bail!("internet sharing is supported on Linux and Windows")
                }
            }
            Self::Schedule { action } => action.run().await?,
            Self::Agents { agent, action } => {
                if let Some(agent) = agent {
                    let exe = std::env::current_exe()?;
                    match action.unwrap_or(Registration::Status) {
                        Registration::Status => {}
                        _ if agent.is_externally_managed() => {
                            bail!("manage this registration in {}", agent.name())
                        }
                        Registration::Register => agent.register(&exe)?,
                        Registration::Unregister => {
                            agent.unregister()?;
                        }
                    }
                    json!({"agent":agent.name(),"status":format!("{:?}",agent.status(&exe)?)})
                } else {
                    json!(mcp::activity())
                }
            }
            Self::Launch {
                device,
                program,
                args,
                user,
                port,
            } => {
                return mcp::launch_cli(
                    json!({"device":device,"program":program,"args":args,"user":user,"port":port}),
                )
                .await;
            }
            Self::Terminal {
                device,
                link,
                ssh_fallback,
                ..
            } => return terminal(device.as_deref(), link, ssh_fallback).await,
        };
        println!("{result}");
        Ok(())
    }
}

async fn terminal(device: Option<&str>, link: Link, ssh_fallback: bool) -> Result<()> {
    use crate::remote_terminal;
    use egui_xterm::{TerminalInput, TerminalIoError, pty::PtyBackend};
    use gui::terminal::Backend;
    use std::io::{Read, Write};
    let mut shell = if let Some(device) = device {
        match remote_terminal::connect_host(device, link.port, link.via, 100, 30).await {
            Ok(remote) => Backend::Remote(remote),
            Err(e) if ssh_fallback => {
                eprintln!("Host terminal unavailable ({e:#}), starting SSH");
                let (addr, _) = crate::client::resolve(device, link.port).await?;
                let config = gui::terminal::ssh_config(
                    addr.ip(),
                    crate::settings::ssh_user(device).as_deref(),
                );
                Backend::Local(Box::new(PtyBackend::spawn(config)?))
            }
            Err(e) => return Err(e),
        }
    } else {
        Backend::Local(Box::new(PtyBackend::spawn(
            remote_terminal::local_shell_config(100, 30),
        )?))
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut buf = [0; 4096];
        while let Ok(n) = input.read(&mut buf) {
            if n == 0 || tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut buf = [0; 8192];
    let mut eof = false;
    loop {
        match shell.poll_read(&mut buf) {
            Ok(0) => {
                if let Some(code) = shell.try_wait()? {
                    ensure!(code == 0, "shell exited with code {code}");
                    return Ok(());
                }
            }
            Ok(n) => {
                let mut out = std::io::stdout().lock();
                out.write_all(&buf[..n])?;
                out.flush()?;
                tokio::task::yield_now().await;
                continue;
            }
            Err(TerminalIoError::Closed) => {
                ensure!(
                    shell.try_wait()?.unwrap_or(0) == 0,
                    "shell exited unsuccessfully"
                );
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
        tokio::select! {
            bytes=rx.recv(),if !eof=>match bytes {
                Some(bytes)=>shell.write_bytes(&bytes)?,
                None=>{eof=true;shell.write_bytes(b"\rexit\r")?;}
            },
            _=tokio::time::sleep(std::time::Duration::from_millis(15))=>{}
        }
    }
}
