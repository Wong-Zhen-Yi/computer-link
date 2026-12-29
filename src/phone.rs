//! The phone power panel uses HTTP inside the encrypted Tailscale tunnel.
//!
//! Access is Tailscale-only: the listener binds the relay's Tailscale address,
//! refuses non-tailnet peers, and checks each connection with `tailscale whois`
//! for an untagged device owned by the same user. There is no separate browser
//! enrollment step.

mod agents;
mod desktop;
mod displays;
mod files;
pub(crate) mod status;
mod terminal;

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header;
#[cfg(test)]
use hyper::header::HeaderValue;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::proto::{self, DEFAULT_PORT, Power, Reply};
use crate::{client, hosting, net, peer, power, settings, tailnet};
use status::{ComputerStatus, StatusReason};

const AGENT_PATH: &str = "/power/agent";
const HOSTING_AGENT_PATH: &str = "/hosting/agent";
const AGENT_HEADER: &str = "x-ord-power-agent";
const HOME: &str = "/power/";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 16;

type PhoneResponse = Response<Full<Bytes>>;

#[derive(Deserialize, Serialize)]
pub struct Status {
    pub address: SocketAddr,
    pub owner: u64,
    pub problem: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
}

fn status_path() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("phone-power-status.json"))
}

pub fn read_status() -> Option<Status> {
    serde_json::from_slice(&std::fs::read(status_path().ok()?).ok()?).ok()
}

fn clear_status() {
    if let Ok(path) = status_path() {
        let _ = std::fs::remove_file(path);
    }
}

struct StatusGuard;
impl Drop for StatusGuard {
    fn drop(&mut self) {
        clear_status();
    }
}

/// Run the power listener in its own process, without capturing the desktop.
/// Automatically restarts onto an updated program when the binary on disk is
/// replaced.
pub async fn run(port: Option<u16>) -> Result<()> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        let Some(program) = run_until_replaced(port).await? else {
            return Ok(());
        };
        log::info!("restarting the background power service on the new version");
        restart_on(program.path())
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        run_listener(port).await;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
async fn run_until_replaced(port: Option<u16>) -> Result<Option<crate::update::Program>> {
    let Some(control) = hosting::Control::bind("phone-power")? else {
        return Ok(None);
    };
    let _ = crate::update::prune_old_copies();
    let program = crate::update::Program::running().ok();
    let (_state, reader) = tokio::sync::watch::channel(hosting::State::Starting);
    let (stop, _stopped) = tokio::sync::oneshot::channel();
    let replaced = async {
        match &program {
            Some(program) => loop {
                tokio::time::sleep(hosting::LOOK_EVERY).await;
                if program.replaced() && !crate::update::in_progress() && !desktop::in_use() {
                    return;
                }
            },
            None => std::future::pending::<()>().await,
        }
    };
    let should_restart = tokio::select! {
        _ = control.serve(reader, stop) => false,
        _ = run_listener(port) => false,
        _ = replaced => true,
    };
    Ok(should_restart.then_some(program).flatten())
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn restart_on(exe: &std::path::Path) -> Result<()> {
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = command.exec();
        Err(e).context("could not restart the background power service on the new version")
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .creation_flags({
                const DETACHED_PROCESS: u32 = 0x0000_0008;
                DETACHED_PROCESS | crate::CREATE_NO_WINDOW
            })
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("could not restart the background power service on the new version")?;
        Ok(())
    }
}

async fn run_listener(port: Option<u16>) {
    clear_status();
    let shutdown = hosting::shutdown_signal();
    tokio::pin!(shutdown);
    let mut retry_delay = Duration::from_secs(3);
    loop {
        let started = std::time::Instant::now();
        let served = tokio::select! {
            _ = &mut shutdown => return,
            served = serve_identity(port) => served,
        };
        if served && started.elapsed() >= Duration::from_secs(30) {
            retry_delay = Duration::from_secs(3);
        } else {
            retry_delay = (retry_delay * 2).min(Duration::from_secs(60));
        }
        tokio::select! {
            _ = &mut shutdown => return,
            _ = tokio::time::sleep(retry_delay) => {}
        }
    }
}

async fn identity(
    port: Option<u16>,
    cache_max_age: Option<Duration>,
) -> Result<(String, SocketAddr, u64)> {
    let port = match port {
        Some(port) => port,
        None => settings::Settings::read_cached()?.port,
    };
    let node = match cache_max_age {
        Some(max_age) => tailnet::local_status_cached(max_age).await?,
        None => tailnet::local_status().await?,
    };
    let ip = node
        .ipv4()
        .filter(|ip| tailnet::is_tailnet_ip(*ip))
        .context("this computer has no Tailscale IPv4 address")?;
    ensure!(
        node.user_id != 0 && node.tags.as_ref().is_none_or(Vec::is_empty),
        "sign in to Tailscale as a user on an untagged device"
    );
    Ok((node.id, SocketAddr::new(ip, port), node.user_id))
}

async fn serve_identity(port: Option<u16>) -> bool {
    let current = match identity(port, Some(Duration::from_secs(30))).await {
        Ok(current) => current,
        Err(e) => {
            log::debug!("phone power waiting for Tailscale: {e:#}");
            return false;
        }
    };
    tokio::select! {
        _ = serve(current.1, current.2) => {}
        _ = async {
            #[cfg(target_os = "linux")]
            let mut addresses = tailnet::AddressChanges::subscribe().ok();
            loop {
                #[cfg(target_os = "linux")]
                let mut netlink_woke = false;
                #[cfg(target_os = "linux")]
                if let Some(watcher) = &addresses {
                    match tokio::time::timeout(Duration::from_secs(60), watcher.changed()).await {
                        Ok(Ok(())) => netlink_woke = true,
                        Ok(Err(_)) => addresses = None,
                        Err(_) => {}
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                #[cfg(not(target_os = "linux"))]
                tokio::time::sleep(Duration::from_secs(60)).await;
                #[cfg(target_os = "linux")]
                let cache_age = if netlink_woke {
                    None
                } else {
                    Some(Duration::from_secs(50))
                };
                #[cfg(not(target_os = "linux"))]
                let cache_age = Some(Duration::from_secs(50));
                if !identity(port, cache_age).await.is_ok_and(|next| next == current) {
                    break;
                }
            }
        } => {}
    }
    true
}

/// Whether the currently running background power service is from a different
/// (typically older) build than this executable.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn power_agent_needs_restart() -> bool {
    let Some(status) = read_status() else {
        // Freshly started power-agent hasn't published its status yet.
        return false;
    };
    let ours = crate::update::commit();
    match (ours, status.commit.as_deref()) {
        (Some(ours), Some(theirs)) => ours != theirs,
        (Some(_), None) => true,
        _ => false,
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub fn start(exe: &std::path::Path) -> Result<()> {
    if hosting::power_agent_running()? {
        if !power_agent_needs_restart() {
            return Ok(());
        }
        log::info!("restarting outdated background power service");
        hosting::stop_power_agent_blocking()?;
    }
    #[cfg(target_os = "linux")]
    let mut child = hosting::spawn_detached(
        exe,
        &["power-agent", "--background"],
        "Computer Link Phone Power",
    )
    .context("could not start the phone power service")?;
    #[cfg(not(target_os = "linux"))]
    let mut child = {
        let mut command = std::process::Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Detach from this console so `cl config` (and other parents) can exit
            // even when PowerShell or a pipe is waiting on the process tree.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            command.creation_flags(DETACHED_PROCESS | crate::CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid in the child is async-signal-safe after fork.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        command
            .args(["power-agent", "--background"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("could not start the phone power service")?
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

async fn serve(address: SocketAddr, owner: u64) {
    let _status = StatusGuard;
    let site = Arc::new(Site::new(address, owner));
    loop {
        let result = async {
            let listener = TcpListener::bind(address)
                .await
                .with_context(|| format!("could not listen on TCP {address}"))?;
            report(address, owner, None);
            listen(listener, site.clone()).await
        }
        .await;
        if let Err(e) = result {
            log::warn!("phone power unavailable: {e:#}");
            report(address, owner, Some(format!("{e:#}")));
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

fn report(address: SocketAddr, owner: u64, problem: Option<String>) {
    let result = status_path().and_then(|path| {
        if let Some(dir) = path.parent() {
            settings::ensure_private_dir(dir)?;
        }
        settings::atomic_write(&path, |file| {
            serde_json::to_writer(
                file,
                &Status {
                    address,
                    owner,
                    problem,
                    commit: crate::update::commit().map(String::from),
                },
            )?;
            Ok(())
        })?;
        settings::ensure_private_file(&path)
    });
    if let Err(e) = result {
        log::debug!("could not publish phone power status: {e:#}");
    }
}

async fn listen(listener: TcpListener, site: Arc<Site>) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => {
                let (stream, peer) = incoming.context("could not accept a phone connection")?;
                if connections.len() < MAX_CONNECTIONS && accepts_peer(peer.ip()) {
                    let site = site.clone();
                    connections.spawn(async move {
                        if let Err(e) = connection(stream, peer.ip(), site).await {
                            log::debug!("phone power connection from {peer} ended: {e:#}");
                        }
                    });
                }
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// The panel is for this computer's own tailnet only. The listener is bound to
/// the Tailscale address, and this also refuses loopback, LAN and public peers
/// (for example a Funnel proxy running on this computer).
fn accepts_peer(ip: IpAddr) -> bool {
    tailnet::is_tailnet_ip(ip)
}

async fn connection(stream: TcpStream, ip: IpAddr, site: Arc<Site>) -> Result<()> {
    let peer = site
        .authorized
        .authorize(ip, site.owner)
        .await
        .inspect_err(|e| log::warn!("refused the phone panel to {ip}: {e:#}"))?;
    let approval_refusal = match crate::trust::check_peer(&peer, ip == site.address.ip()) {
        Ok(crate::trust::Decision::Allowed) => None,
        Ok(crate::trust::Decision::PendingApproval) => {
            log::info!(
                "refused phone power connection from {} ({}): waiting for per-device approval",
                peer.device,
                peer.node
            );
            Some(crate::trust::refusal_message(&peer.device))
        }
        Err(e) => {
            log::warn!(
                "could not check device approval for phone connection from {}: {e:#}",
                peer.device
            );
            Some("Could not verify device approval on this host.".into())
        }
    };
    let service = service_fn(|request| async {
        if let Some(reason) = &approval_refusal {
            return Ok::<_, Infallible>(message(StatusCode::FORBIDDEN, reason));
        }
        Ok::<_, Infallible>(site.respond(request, &peer.device, ip).await)
    });
    timeout(
        Duration::from_secs(300),
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(IO_TIMEOUT)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service),
    )
    .await??;
    Ok(())
}

fn authority(address: SocketAddr) -> String {
    if address.port() == 80 {
        address.ip().to_string()
    } else {
        address.to_string()
    }
}

/// Panel URL on this relay. Open it from any phone already on the same
/// Tailscale account; whois is the access check.
pub fn panel_url(address: SocketAddr) -> String {
    format!("http://{}{HOME}", authority(address))
}

struct Site {
    address: SocketAddr,
    owner: u64,
    authority: String,
    origin: String,
    authorized: tailnet::Authorized,
    devices_cache: tokio::sync::Mutex<Option<(std::time::Instant, Vec<Device>)>>,
    terminals: terminal::TerminalManager,
}

impl Site {
    const DEVICES_TTL: Duration = Duration::from_secs(5);

    fn new(address: SocketAddr, owner: u64) -> Self {
        let authority = authority(address);
        Self {
            address,
            owner,
            origin: format!("http://{authority}"),
            authority,
            authorized: tailnet::Authorized::default(),
            devices_cache: tokio::sync::Mutex::new(None),
            terminals: terminal::TerminalManager::default(),
        }
    }

    async fn respond(&self, request: Request<Incoming>, peer: &str, ip: IpAddr) -> PhoneResponse {
        let headers = request.headers();
        if headers
            .get(header::HOST)
            .is_none_or(|host| *host != self.authority)
        {
            return message(
                StatusCode::MISDIRECTED_REQUEST,
                "Open the Tailscale IP link.",
            );
        }
        let method = request.method();
        if request.uri().path() == AGENT_PATH && method == Method::POST {
            if !valid_agent_post(headers) {
                return message(
                    StatusCode::FORBIDDEN,
                    "Expected a Computer Link power service request.",
                );
            }
            let action = match json::<Power>(request).await {
                Ok(action) => action,
                Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
            };
            log::info!("{peer} requested {action:?} from the power service");
            return match power::execute(action).await {
                Ok(()) => message(StatusCode::OK, power::accepted_message(action)),
                Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
            };
        }
        if request.uri().path() == HOSTING_AGENT_PATH && method == Method::POST {
            if !valid_agent_post(headers) {
                return message(
                    StatusCode::FORBIDDEN,
                    "Expected a Computer Link hosting service request.",
                );
            }
            let req = match json::<HostingRequest>(request).await {
                Ok(req) => req,
                Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
            };
            log::info!(
                "{peer} requested {} hosting from the background service",
                if req.enable { "starting" } else { "stopping" }
            );
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            let result = if req.enable {
                hosting::start_and_wait_ready().await
            } else {
                hosting::stop().await
            };
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            let result: Result<()> = Err(anyhow::anyhow!(
                "Remote hosting control is not supported on this OS."
            ));
            return match result {
                Ok(()) => message(
                    StatusCode::OK,
                    if req.enable {
                        "Hosting started."
                    } else {
                        "Hosting stopped."
                    },
                ),
                Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
            };
        }
        let is_upload = request.uri().path() == "/power/files/upload";
        if method == Method::POST {
            let ok = if is_upload {
                valid_upload_post(headers, &self.origin)
            } else {
                valid_post(headers, &self.origin)
            };
            if !ok {
                return message(
                    StatusCode::FORBIDDEN,
                    "Open the Computer Link power panel to send this request.",
                );
            }
        }
        match (method, request.uri().path()) {
            (&Method::GET, HOME) => response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                include_str!("../web/power/index.html"),
            ),
            (&Method::GET, "/power/app.js") => response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("../web/power/app.js"),
            ),
            (&Method::GET, "/power/tools.js") => response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("../web/power/tools.js"),
            ),
            (&Method::GET, "/power/app.css") => response(
                StatusCode::OK,
                "text/css; charset=utf-8",
                include_str!("../web/power/app.css"),
            ),
            (&Method::GET, "/power/screens.js") => response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("../web/power/screens.js"),
            ),
            (&Method::GET, "/power/request.js") => response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("../web/power/request.js"),
            ),
            (&Method::GET, "/power/base.css") => response(
                StatusCode::OK,
                "text/css; charset=utf-8",
                include_str!("../web/power/base.css"),
            ),
            (&Method::GET, "/power/icon.png") => response(
                StatusCode::OK,
                "image/png",
                include_bytes!("../assets/icons/128.png").as_slice(),
            ),
            (&Method::GET, "/power/desktop") => response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                include_str!("../web/power/desktop.html"),
            ),
            (&Method::GET, "/power/desktop.js") => response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("../web/power/desktop.js"),
            ),
            (&Method::GET, "/power/desktop.css") => response(
                StatusCode::OK,
                "text/css; charset=utf-8",
                include_str!("../web/power/desktop.css"),
            ),
            (&Method::POST, "/power/desktop/offer") => {
                let offer = match json_within::<desktop::Offer>(request, 32 * 1024).await {
                    Ok(offer) => offer,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.desktop(offer, peer, ip).await {
                    Ok(answer) => response(StatusCode::OK, "application/sdp", answer),
                    Err(e) => {
                        log::warn!("{peer} could not open a desktop from a browser: {e:#}");
                        let status = if e.is::<desktop::Busy>() {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::BAD_REQUEST
                        };
                        message(status, &format!("{e:#}"))
                    }
                }
            }
            (&Method::GET, "/power/devices") => {
                let force = status::parse_query_param(request.uri().query(), "refresh")
                    .is_some_and(|v| v == "1" || v == "true");
                match self.devices_fresh(force).await {
                    Ok(devices) => json_response(&devices),
                    Err(e) => message(StatusCode::SERVICE_UNAVAILABLE, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/resolve") => {
                let Some(target) = status::parse_query_param(request.uri().query(), "target")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                else {
                    return message(StatusCode::BAD_REQUEST, "Enter a Tailscale name or IP.");
                };
                match self.resolve_manual(&target).await {
                    Ok(device) => json_response(&device),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/status") => {
                let query = request.uri().query();
                let (address, port) = match status::parse_status_query(query) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                let detail = status::parse_detail(query);
                match self.computer_status(address, port.get(), detail).await {
                    Ok(status) => json_response(&status),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/picture") => {
                let query = request.uri().query();
                let (address, port) = match status::parse_status_query(query) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self
                    .picture(address, port.get(), status::parse_screen(query))
                    .await
                {
                    Ok(jpeg) => response(StatusCode::OK, "image/jpeg", jpeg),
                    Err(e) => message(StatusCode::NOT_FOUND, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/request") => {
                let command = match json::<PowerRequest>(request).await {
                    Ok(command) => command,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.run_power(command, peer).await {
                    Ok(message_text) => message(StatusCode::OK, message_text),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/hosting") => {
                let req = match json::<RemoteHostingRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.run_hosting(req, peer).await {
                    Ok(msg) => message(StatusCode::OK, &msg),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/session/end") => {
                let req = match json::<TargetPortRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.end_host_session(req, peer).await {
                    Ok(msg) => message(StatusCode::OK, &msg),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/process/stop") => {
                let req = match json::<StopProcessRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.stop_process(req, peer).await {
                    Ok(msg) => message(StatusCode::OK, &msg),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/fan") => {
                let req = match json::<SetFanRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.set_fan(req, peer).await {
                    Ok(msg) => message(StatusCode::OK, &msg),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/clipboard") => {
                let req = match json_within::<ClipboardRequest>(request, 1024 * 1024).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.push_clipboard(req, peer).await {
                    Ok(()) => message(StatusCode::OK, "Copied to computer."),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/sessions") => json_response(&desktop::list_sessions()),
            (&Method::POST, "/power/sessions/close") => {
                let req = match json::<SessionCloseRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if desktop::close_session(&req.id) {
                    message(StatusCode::OK, "Session closed.")
                } else {
                    message(StatusCode::NOT_FOUND, "Session already ended.")
                }
            }
            (&Method::GET, "/power/files/list") => {
                let query = request.uri().query();
                let (address, port) = match status::parse_status_query(query) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                let path = status::parse_query_param(query, "path").filter(|s| !s.is_empty());
                match files::list_remote(address, port.get(), path).await {
                    Ok(list) => json_response(&list),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/files/upload") => {
                let query = request.uri().query();
                let (address, port) = match status::parse_status_query(query) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                let Some(name) = status::parse_query_param(query, "name").filter(|s| !s.is_empty())
                else {
                    return message(StatusCode::BAD_REQUEST, "Missing file name.");
                };
                let folder = status::parse_query_param(query, "folder").filter(|s| !s.is_empty());
                let body = match timeout(
                    Duration::from_secs(240),
                    Limited::new(request.into_body(), files::MAX_UPLOAD_BYTES).collect(),
                )
                .await
                {
                    Ok(Ok(collected)) => collected.to_bytes(),
                    Ok(Err(_)) => {
                        return message(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "File is too large to upload through the panel.",
                        );
                    }
                    Err(_) => return message(StatusCode::REQUEST_TIMEOUT, "Upload timed out."),
                };
                log::info!(
                    "{peer} uploading {name} ({} bytes) to {address}",
                    body.len()
                );
                match files::upload_remote(address, port.get(), folder, &name, &body).await {
                    Ok(summary) => message(StatusCode::OK, &summary),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/files/download") => {
                let query = request.uri().query();
                let (address, port) = match status::parse_status_query(query) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                let Some(path) = status::parse_query_param(query, "path").filter(|s| !s.is_empty())
                else {
                    return message(StatusCode::BAD_REQUEST, "Missing file path.");
                };
                match files::download_remote(address, port.get(), &path).await {
                    Ok((name, bytes)) => download_response(&name, bytes),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/files/received") => match files::list_received() {
                Ok(list) => json_response(&list),
                Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
            },
            (&Method::GET, "/power/files/received/get") => {
                let Some(name) = status::parse_query_param(request.uri().query(), "name")
                    .filter(|s| !s.is_empty())
                else {
                    return message(StatusCode::BAD_REQUEST, "Missing file name.");
                };
                match files::read_received(&name) {
                    Ok((safe, bytes)) => download_response(&safe, bytes),
                    Err(e) => message(StatusCode::NOT_FOUND, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/sync") => {
                let req = match json_within::<files::SyncRequest>(request, 8192).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(req.address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                log::info!("{peer} started folder sync with {}", req.address);
                match files::run_folder_sync(req).await {
                    Ok(result) => json_response(&result),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/backups") => match files::list_backups() {
                Ok(list) => json_response(&list),
                Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
            },
            (&Method::POST, "/power/backups/run") => {
                let req = match json::<files::BackupRunRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                log::info!("{peer} started scheduled backup #{}", req.id);
                match files::run_backup(req).await {
                    Ok(result) => json_response(&result),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/terminal/open") => {
                let req = match json::<terminal::OpenRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(req.address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                log::info!("{peer} opened terminal to {}", req.address);
                match self.terminals.open(req).await {
                    Ok(reply) => json_response(&reply),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/terminal/poll") => {
                let Some(id) = status::parse_query_param(request.uri().query(), "id")
                    .filter(|s| !s.is_empty())
                else {
                    return message(StatusCode::BAD_REQUEST, "Missing terminal id.");
                };
                match self.terminals.poll(&id) {
                    Ok(reply) => json_response(&reply),
                    Err(e) => message(StatusCode::NOT_FOUND, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/terminal/input") => {
                let req = match json_within::<terminal::InputRequest>(request, 32 * 1024).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.terminals.input(req) {
                    Ok(()) => message(StatusCode::OK, "ok"),
                    Err(e) => message(StatusCode::NOT_FOUND, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/terminal/resize") => {
                let req = match json::<terminal::ResizeRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                match self.terminals.resize(req) {
                    Ok(()) => message(StatusCode::OK, "ok"),
                    Err(e) => message(StatusCode::NOT_FOUND, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/terminal/close") => {
                let req = match json::<terminal::CloseRequest>(request).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                self.terminals.close(&req.id);
                message(StatusCode::OK, "ok")
            }
            (&Method::GET, "/power/displays") => {
                let (address, port) = match status::parse_status_query(request.uri().query()) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                match displays::query(
                    address,
                    port.get(),
                    crate::display_topology::DisplayCommand::State,
                )
                .await
                {
                    Ok(state) => json_response(&state),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::POST, "/power/displays") => {
                let req = match json_within::<displays::DisplaysPost>(request, 16 * 1024).await {
                    Ok(req) => req,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                if let Err(e) = self.ensure_tailnet_target(req.address).await {
                    return message(StatusCode::BAD_REQUEST, &format!("{e:#}"));
                }
                log::info!("{peer} changed display topology on {}", req.address);
                match displays::query(req.address, req.port.get(), req.command).await {
                    Ok(state) => json_response(&state),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            (&Method::GET, "/power/agents") => {
                let (address, port) = match status::parse_status_query(request.uri().query()) {
                    Ok(target) => target,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &e.to_string()),
                };
                let device = match self.device_or_manual(address).await {
                    Ok(d) => d,
                    Err(e) => return message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                };
                match agents::fetch(address, port.get(), &device.name, device.relay).await {
                    Ok(view) => json_response(&view),
                    Err(e) => message(StatusCode::BAD_REQUEST, &format!("{e:#}")),
                }
            }
            _ => message(StatusCode::NOT_FOUND, "Page not found."),
        }
    }

    async fn devices(&self) -> Result<Vec<Device>> {
        self.devices_fresh(false).await
    }

    async fn devices_fresh(&self, force: bool) -> Result<Vec<Device>> {
        let mut cache = self.devices_cache.lock().await;
        if !force
            && let Some((at, devices)) = cache.as_ref()
            && at.elapsed() < Self::DEVICES_TTL
        {
            return Ok(devices.clone());
        }
        let status = tailnet::status().await?;
        ensure!(
            status.self_node.user_id == self.owner
                && status.self_node.ipv4() == Some(self.address.ip())
                && status.self_node.tags.as_ref().is_none_or(Vec::is_empty),
            "The relay's Tailscale identity changed. Restart the phone power service on that computer."
        );
        let mut devices: Vec<_> = status
            .hosts()
            .chain(std::iter::once(&status.self_node))
            .filter_map(|node| {
                let ip = node.ipv4().filter(|ip| tailnet::is_tailnet_ip(*ip))?;
                let relay = ip == self.address.ip();
                let (relayed, relay_region) = match node.path() {
                    tailnet::Path::Relay(region) => (true, region),
                    _ => (false, String::new()),
                };
                Some(Device {
                    address: ip,
                    name: node.short_name().to_owned(),
                    dns: node.dns().to_owned(),
                    os: node.os.clone(),
                    last_seen: node.last_seen(),
                    relayed,
                    relay_region,
                    relay,
                    online: node.online,
                    port: if relay {
                        self.address.port()
                    } else {
                        DEFAULT_PORT
                    },
                })
            })
            .collect();
        devices.sort_by(|a, b| (a.relay, &a.name, a.address).cmp(&(b.relay, &b.name, b.address)));
        *cache = Some((std::time::Instant::now(), devices.clone()));
        Ok(devices)
    }

    async fn device(&self, address: Ipv4Addr) -> Result<Device> {
        self.devices()
            .await?
            .into_iter()
            .find(|d| d.address == IpAddr::V4(address))
            .context("Choose a computer on your Tailscale account.")
    }

    async fn device_or_manual(&self, address: Ipv4Addr) -> Result<Device> {
        if let Ok(found) = self.device(address).await {
            return Ok(found);
        }
        let ip = IpAddr::V4(address);
        ensure!(
            tailnet::is_tailnet_ip(ip),
            "Choose a computer on your Tailscale account."
        );
        Ok(Device {
            address: ip,
            name: address.to_string(),
            dns: String::new(),
            os: String::new(),
            last_seen: None,
            relayed: false,
            relay_region: String::new(),
            relay: ip == self.address.ip(),
            online: true,
            port: DEFAULT_PORT,
        })
    }

    async fn ensure_tailnet_target(&self, address: Ipv4Addr) -> Result<()> {
        ensure!(
            tailnet::is_tailnet_ip(IpAddr::V4(address)),
            "Choose a Tailscale address."
        );
        Ok(())
    }

    async fn resolve_manual(&self, target: &str) -> Result<Device> {
        if let Ok(ip) = target.parse::<Ipv4Addr>() {
            return self.device_or_manual(ip).await;
        }
        let needle = target.trim().to_ascii_lowercase();
        if let Some(found) = self.devices_fresh(true).await?.into_iter().find(|d| {
            d.name.eq_ignore_ascii_case(&needle)
                || d.dns.eq_ignore_ascii_case(&needle)
                || d.address.to_string() == needle
        }) {
            return Ok(found);
        }
        let (addr, _) = client::resolve(target, DEFAULT_PORT).await?;
        let IpAddr::V4(v4) = addr.ip() else {
            anyhow::bail!("Enter a Tailscale IPv4 address or device name.");
        };
        self.device_or_manual(v4).await
    }

    /// Probe + one Load reading for the selected phone-panel computer.
    async fn computer_status(
        &self,
        address: Ipv4Addr,
        port: u16,
        want_detail: bool,
    ) -> Result<ComputerStatus> {
        let device = self.device_or_manual(address).await?;
        if !device.online {
            return Ok(status::status_offline());
        }
        let addr = SocketAddr::new(device.address, port);
        let endpoint = net::client()?;
        let probed =
            match timeout(Duration::from_secs(5), client::probe(&endpoint, addr, None)).await {
                Ok(Ok(probed)) => probed,
                Ok(Err(_)) => {
                    return Ok(status::status_unreachable(true, StatusReason::Unreachable));
                }
                Err(_) => {
                    return Ok(status::status_unreachable(true, StatusReason::Timeout));
                }
            };
        let (load, hardware, activity, fans, activity_precision, host_jobs) =
            match timeout(Duration::from_secs(5), one_load(&endpoint, addr)).await {
                Ok(Ok(reading)) => (
                    Some(reading.0),
                    Some(reading.1),
                    Some(reading.2),
                    Some(reading.3),
                    Some(reading.4),
                    Some(reading.5),
                ),
                Ok(Err(e)) => {
                    log::debug!("phone status load for {}: {e:#}", device.name);
                    (None, None, None, None, None, None)
                }
                Err(_) => {
                    log::debug!("phone status load for {} timed out", device.name);
                    (None, None, None, None, None, None)
                }
            };
        let jobs = status::detect_running_jobs(
            activity.as_ref(),
            activity_precision.as_ref(),
            load.as_ref(),
            host_jobs.as_ref(),
        );
        let detail = if want_detail {
            match (load, hardware.as_ref(), activity, fans, activity_precision) {
                (Some(l), Some(h), Some(a), Some(f), Some(p)) => {
                    Some(status::HardwareDetail::from_host(l, h.clone(), a, f, p))
                }
                _ => None,
            }
        } else {
            None
        };
        Ok(status::status_reachable(
            probed.info.busy,
            probed.info.os,
            probed.commit,
            probed.choose_monitor,
            load,
            hardware.as_ref(),
            detail,
            probed.displays,
            jobs,
        ))
    }

    /// A picture of one of a computer's screens.
    async fn picture(&self, address: Ipv4Addr, port: u16, screen: Option<u32>) -> Result<Vec<u8>> {
        let device = self.device_or_manual(address).await?;
        ensure!(device.online, "That computer is offline.");
        crate::preview::still(SocketAddr::new(device.address, port), screen).await
    }

    async fn desktop(&self, offer: desktop::Offer, peer: &str, phone: IpAddr) -> Result<String> {
        let device = self.device_or_manual(offer.address).await?;
        log::info!(
            "{peer} opened the desktop of {} from a browser",
            device.name
        );
        desktop::start(offer, self.address.ip(), phone).await
    }

    async fn run_hosting(&self, req: RemoteHostingRequest, peer: &str) -> Result<String> {
        let device = self.device_or_manual(req.address).await?;
        log::info!(
            "{peer} requested {} hosting on {} from the phone panel",
            if req.enable { "starting" } else { "stopping" },
            device.name
        );
        if device.relay {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            {
                if req.enable {
                    hosting::start_and_wait_ready().await?;
                    return Ok("Hosting started.".into());
                } else {
                    hosting::stop().await?;
                    return Ok("Hosting stopped.".into());
                }
            }
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            anyhow::bail!("Remote hosting control is not supported on this OS.");
        }
        let addr = SocketAddr::new(device.address, req.port.get());
        if req.enable {
            match request_hosting_agent(addr, true).await? {
                AgentReply::Accepted => Ok(format!("Started hosting on {}.", device.name)),
                AgentReply::Unsupported => anyhow::bail!(
                    "{} runs an older power service that does not support starting hosting remotely.",
                    device.name
                ),
                AgentReply::Unreachable => anyhow::bail!(
                    "Could not reach the power service on {}. Check that it is online and running Computer Link.",
                    device.name
                ),
            }
        } else {
            // Try the background agent first, then fall back to QUIC StopHosting.
            if matches!(
                request_hosting_agent(addr, false).await,
                Ok(AgentReply::Accepted)
            ) {
                return Ok(format!("Stopped hosting on {}.", device.name));
            }
            match peer::call_tailscale(
                addr,
                proto::Request::StopHosting,
                Duration::from_secs(8),
                b"phone stop hosting",
            )
            .await?
            {
                Some(Reply::HostingAccepted) => Ok(format!("Stopped hosting on {}.", device.name)),
                Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
                _ => anyhow::bail!("Could not stop hosting on {}.", device.name),
            }
        }
    }

    async fn end_host_session(&self, req: TargetPortRequest, peer: &str) -> Result<String> {
        let device = self.device_or_manual(req.address).await?;
        log::info!(
            "{peer} requested ending active session on {} from the phone panel",
            device.name
        );
        let addr = SocketAddr::new(device.address, req.port.get());
        match peer::call_tailscale(
            addr,
            proto::Request::EndSession,
            Duration::from_secs(8),
            b"phone end session",
        )
        .await?
        {
            Some(Reply::SessionEnded(true)) => Ok(format!("Ended the session on {}.", device.name)),
            Some(Reply::SessionEnded(false)) => {
                Ok(format!("No active session on {}.", device.name))
            }
            Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
            _ => anyhow::bail!("{} did not answer the disconnect request.", device.name),
        }
    }

    async fn stop_process(&self, req: StopProcessRequest, peer: &str) -> Result<String> {
        let device = self.device_or_manual(req.address).await?;
        ensure!(!req.name.trim().is_empty(), "Missing process name.");
        log::info!(
            "{peer} requested stopping {} (pid {}) on {}",
            req.name,
            req.pid,
            device.name
        );
        let addr = SocketAddr::new(device.address, req.port.get());
        match peer::call_tailscale(
            addr,
            proto::Request::StopProcess {
                pid: req.pid,
                name: req.name.clone(),
            },
            Duration::from_secs(8),
            b"phone stop process",
        )
        .await?
        {
            Some(Reply::ProcessStopped) => {
                Ok(format!("Asked {} to stop on {}.", req.name, device.name))
            }
            Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
            _ => anyhow::bail!("{} did not answer the stop request.", device.name),
        }
    }

    async fn set_fan(&self, req: SetFanRequest, peer: &str) -> Result<String> {
        let device = self.device_or_manual(req.address).await?;
        let target = match req.mode.as_str() {
            "auto" => proto::FanTarget::Auto,
            "full" | "max" => proto::FanTarget::Full,
            "percent" | "manual" => {
                let pct = req.percent.context("Missing fan speed percentage.")?;
                proto::FanTarget::Percent(pct.min(100))
            }
            other => anyhow::bail!("Unknown fan mode '{other}'."),
        };
        log::info!(
            "{peer} requested setting fan {:?} to {:?} on {}",
            req.id,
            target,
            device.name
        );
        let addr = SocketAddr::new(device.address, req.port.get());
        match peer::call_tailscale(
            addr,
            proto::Request::SetFan { id: req.id, target },
            Duration::from_secs(8),
            b"phone fan control",
        )
        .await?
        {
            Some(Reply::FanSet(_)) => Ok(format!("Updated fan speed on {}.", device.name)),
            Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
            _ => anyhow::bail!("{} did not answer the fan control request.", device.name),
        }
    }

    async fn push_clipboard(&self, req: ClipboardRequest, peer: &str) -> Result<()> {
        let device = self.device_or_manual(req.address).await?;
        ensure!(
            req.text.len() <= crate::clipboard::MAX_TEXT,
            "Clipboard text is too large."
        );
        log::info!("{peer} pushed clipboard text to {}", device.name);
        let addr = SocketAddr::new(device.address, req.port.get());
        match peer::call_tailscale(
            addr,
            proto::Request::Clipboard { text: req.text },
            Duration::from_secs(8),
            b"phone clipboard",
        )
        .await?
        {
            Some(Reply::Clipboard) => Ok(()),
            Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
            _ => anyhow::bail!("{} did not accept the clipboard update.", device.name),
        }
    }

    async fn run_power(&self, request: PowerRequest, peer: &str) -> Result<&'static str> {
        let device = self.device(request.address).await?;
        let action = match request.action {
            PhoneAction::Sleep => Power::Sleep,
            PhoneAction::Shutdown => Power::Shutdown,
            PhoneAction::Restart => Power::Restart,
            PhoneAction::Wake => {
                ensure!(
                    !device.relay,
                    "Open the panel on another awake computer running Computer Link on this LAN to wake this computer."
                );
                let mac = power::parse_mac(request.mac.as_deref().unwrap_or_default())?;
                Power::Wake { mac }
            }
        };
        log::info!(
            "{peer} requested {action:?} for {} from the phone panel",
            device.name
        );
        if device.relay || matches!(action, Power::Wake { .. }) {
            power::execute(action).await?;
        } else {
            let address = SocketAddr::new(device.address, request.port.get());
            power::request_remote(address, action)
                .await
                .with_context(|| {
                    format!(
                        "Check the Computer Link power service on {} (cl config or cl power-agent)",
                        device.name
                    )
                })?;
        }
        Ok(power::accepted_message(action))
    }
}

#[derive(Clone, Serialize)]
struct Device {
    address: IpAddr,
    name: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    dns: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_seen: Option<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    relayed: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    relay_region: String,
    relay: bool,
    online: bool,
    port: u16,
}

async fn one_load(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
) -> Result<(
    proto::HostLoad,
    proto::HostHardware,
    proto::HostActivity,
    proto::HostFans,
    proto::HostActivityPrecision,
    proto::HostJobs,
)> {
    let conn = client::open(endpoint, addr).await?;
    let (_send, mut recv) = peer::open_control_stream(&conn, proto::Request::Load).await?;
    let reply = timeout(Duration::from_secs(5), proto::read_msg::<Reply>(&mut recv))
        .await
        .context("the host did not answer load")?
        .context("the host closed before answering load")?;
    match reply {
        Some(Reply::Load) => {}
        Some(Reply::Refused(why)) => anyhow::bail!("{why}"),
        _ => anyhow::bail!("unexpected load reply"),
    }
    let Some((load, hardware, activity, fans, activity_precision, host_jobs)) =
        timeout(Duration::from_secs(5), proto::read_load(&mut recv))
            .await
            .context("the host stopped sending load")??
    else {
        anyhow::bail!("the host stopped sending load");
    };
    conn.close(0u32.into(), b"phone status load done");
    Ok((
        load,
        hardware,
        activity,
        fans,
        activity_precision,
        host_jobs,
    ))
}

#[derive(Deserialize)]
struct PowerRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
    action: PhoneAction,
    mac: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct HostingRequest {
    enable: bool,
}

#[derive(Deserialize)]
struct RemoteHostingRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
    enable: bool,
}

#[derive(Deserialize)]
struct TargetPortRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
}

#[derive(Deserialize)]
struct StopProcessRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
    pid: u32,
    name: String,
}

#[derive(Deserialize)]
struct SetFanRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
    id: Option<String>,
    mode: String,
    percent: Option<u8>,
}

#[derive(Deserialize)]
struct ClipboardRequest {
    address: Ipv4Addr,
    port: NonZeroU16,
    text: String,
}

#[derive(Deserialize)]
struct SessionCloseRequest {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PhoneAction {
    Sleep,
    Shutdown,
    Restart,
    Wake,
}

// Native clients have the same-owner Tailscale permission that QUIC power
// requests use. Browsers cannot set this header cross-origin without CORS.
fn valid_agent_post(headers: &header::HeaderMap) -> bool {
    !headers.contains_key(header::ORIGIN)
        && headers.get(AGENT_HEADER).is_some_and(|value| *value == "1")
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| *value == "application/json")
}

/// Outcome of a native background-service POST over Tailscale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentReply {
    /// The remote service accepted and completed the request.
    Accepted,
    /// Could not open a TCP connection to the remote service (not running or
    /// blocked by firewall).
    Unreachable,
    /// Connected to the remote service, but it does not implement this endpoint
    /// (older Computer Link build).
    Unsupported,
}

/// A missing listener or route permits a legacy QUIC attempt. A failed request
/// after connect is ambiguous and must never be sent again automatically.
pub(crate) async fn request_agent(address: SocketAddr, action: Power) -> Result<bool> {
    Ok(post_agent(address, AGENT_PATH, &action).await? == AgentReply::Accepted)
}

/// Sends a remote start/stop hosting request to another device's background
/// power service over Tailscale.
pub(crate) async fn request_hosting_agent(address: SocketAddr, enable: bool) -> Result<AgentReply> {
    post_agent(address, HOSTING_AGENT_PATH, &HostingRequest { enable }).await
}

async fn post_agent<T: Serialize>(address: SocketAddr, path: &str, body: &T) -> Result<AgentReply> {
    ensure!(
        tailnet::is_tailnet_ip(address.ip()),
        "Choose a Tailscale address."
    );
    let Ok(Ok(stream)) = timeout(IO_TIMEOUT, TcpStream::connect(address)).await else {
        return Ok(AgentReply::Unreachable);
    };
    let result = timeout(Duration::from_secs(39), async {
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let request = Request::post(path)
            .header(header::HOST, authority(address))
            .header(header::CONTENT_TYPE, "application/json")
            .header(AGENT_HEADER, "1")
            .body(Full::new(Bytes::from(serde_json::to_vec(body)?)))?;
        let request = async {
            let response = sender.send_request(request).await?;
            let status = response.status();
            let body = Limited::new(response.into_body(), 8192)
                .collect()
                .await
                .map_err(|_| anyhow::anyhow!("invalid power service response"))?;
            anyhow::Ok((status, body.to_bytes()))
        };
        let (_, response) = tokio::join!(connection, request);
        response
    })
    .await;
    match result {
        Ok(Ok((StatusCode::NOT_FOUND, _))) => Ok(AgentReply::Unsupported),
        Ok(Ok((StatusCode::FORBIDDEN, body)))
            // A power service without the agent path refuses it like a
            // browser request.
            if body == "Open the Computer Link power panel to send this request." =>
        {
            Ok(AgentReply::Unsupported)
        }
        Ok(Ok((StatusCode::OK, _))) => Ok(AgentReply::Accepted),
        Ok(Ok((_, body))) => anyhow::bail!("{}", String::from_utf8_lossy(&body)),
        _ => anyhow::bail!(
            "No power service reply from {address}. Check that it runs the updated Computer Link power service. If it disconnected during this request, check whether the action took effect."
        ),
    }
}

fn valid_post(headers: &header::HeaderMap, origin: &str) -> bool {
    headers
        .get(header::ORIGIN)
        .is_some_and(|value| *value == origin)
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| *value == "application/json")
}

fn valid_upload_post(headers: &header::HeaderMap, origin: &str) -> bool {
    headers
        .get(header::ORIGIN)
        .is_some_and(|value| *value == origin)
}

fn json_response<T: Serialize>(value: &T) -> PhoneResponse {
    response(
        StatusCode::OK,
        "application/json",
        serde_json::to_vec(value).expect("response JSON is serializable"),
    )
}

fn download_response(name: &str, bytes: Vec<u8>) -> PhoneResponse {
    let mut resp = response(StatusCode::OK, "application/octet-stream", bytes);
    if let Ok(val) = header::HeaderValue::from_str(&files::content_disposition(name)) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    resp
}

async fn json<T: serde::de::DeserializeOwned>(request: Request<Incoming>) -> Result<T> {
    json_within(request, 2048).await
}

async fn json_within<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
    limit: usize,
) -> Result<T> {
    let body = timeout(
        IO_TIMEOUT,
        Limited::new(request.into_body(), limit).collect(),
    )
    .await
    .context("Request body timed out.")?
    .map_err(|_| anyhow::anyhow!("Could not read the request body."))?;
    serde_json::from_slice(&body.to_bytes()).context("Invalid request data.")
}

fn message(status: StatusCode, text: &str) -> PhoneResponse {
    response(status, "text/plain; charset=utf-8", text.to_owned())
}

fn response(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Bytes>,
) -> PhoneResponse {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        // Keep the Origin header on same-origin POSTs in WebKit.
        .header(header::REFERRER_POLICY, "same-origin")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::X_FRAME_OPTIONS, "DENY")
        // Screen previews use object URLs for bytes fetched from this panel.
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob:; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
        )
        .header(
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
        )
        .header("cross-origin-resource-policy", "same-origin")
        .header("cross-origin-opener-policy", "same-origin")
        .body(Full::new(body.into()))
        .expect("response headers are valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_power_posts_require_the_agent_header_and_reject_browser_origins() {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(!valid_agent_post(&headers));
        headers.insert(AGENT_HEADER, HeaderValue::from_static("1"));
        assert!(valid_agent_post(&headers));
        for origin in ["null", "http://100.64.1.2:47820", "https://example.org"] {
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
            assert!(!valid_agent_post(&headers));
        }
    }

    #[test]
    fn power_responses_send_hardening_headers() {
        let response = message(StatusCode::OK, "ok");
        assert_eq!(
            response.headers().get("permissions-policy").unwrap(),
            "camera=(), microphone=(), geolocation=(), payment=(), usb=()"
        );
        assert_eq!(
            response
                .headers()
                .get("cross-origin-resource-policy")
                .unwrap(),
            "same-origin"
        );
        assert_eq!(
            response
                .headers()
                .get("cross-origin-opener-policy")
                .unwrap(),
            "same-origin"
        );
    }

    #[test]
    fn power_posts_require_json_from_the_exact_tailscale_origin() {
        let site = Site::new("100.64.1.2:47820".parse().unwrap(), 1);
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(!valid_post(&headers, &site.origin));
        for origin in [
            "null",
            "https://100.64.1.2:47820",
            "http://100.64.1.2",
            "https://example.org",
        ] {
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
            assert!(!valid_post(&headers, &site.origin));
        }
        headers.insert(header::ORIGIN, HeaderValue::from_str(&site.origin).unwrap());
        assert!(valid_post(&headers, &site.origin));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(!valid_post(&headers, &site.origin));
    }

    #[test]
    fn only_tailscale_peers_reach_the_panel() {
        for ip in ["100.64.1.2", "100.127.255.254", "fd7a:115c:a1e0::1"] {
            assert!(accepts_peer(ip.parse().unwrap()), "{ip} should be allowed");
        }
        for ip in [
            "127.0.0.1",
            "::1",
            "192.168.1.20",
            "10.0.0.5",
            "172.16.0.9",
            "169.254.1.1",
            "100.128.0.1",
            "8.8.8.8",
            "2001:db8::1",
        ] {
            assert!(!accepts_peer(ip.parse().unwrap()), "{ip} should be refused");
        }
    }

    #[test]
    fn panel_links_name_only_the_tailscale_address() {
        let address: SocketAddr = "100.64.1.2:47820".parse().unwrap();
        assert_eq!(authority(address), "100.64.1.2:47820");
        assert_eq!(authority("100.64.1.2:80".parse().unwrap()), "100.64.1.2");
        assert_eq!(panel_url(address), "http://100.64.1.2:47820/power/");
        assert_eq!(
            panel_url("100.64.1.2:80".parse().unwrap()),
            "http://100.64.1.2/power/"
        );
    }

    #[test]
    fn status_deserializes_legacy_json_without_commit_and_detects_outdated_service() {
        let legacy: Status =
            serde_json::from_str(r#"{"address":"100.64.1.2:47820","owner":1,"problem":null}"#)
                .unwrap();
        assert_eq!(legacy.commit, None);

        let current = Status {
            address: "100.64.1.2:47820".parse().unwrap(),
            owner: 1,
            problem: None,
            commit: Some("abc1234".into()),
        };
        let encoded = serde_json::to_string(&current).unwrap();
        let decoded: Status = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.commit.as_deref(), Some("abc1234"));
    }
}
