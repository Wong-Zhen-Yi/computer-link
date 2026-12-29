//! The computer you sit at: shows the host's screen and sends it your input.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;
use gstreamer_video::prelude::*;
use tokio::sync::{mpsc, watch};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

use crate::events::Microphone;
use crate::lan::saved::{self, SavedHost};
use crate::lan::{self, Route};
use crate::media::{self, Pipe};
use crate::net::Traffic;
use crate::profile::{FpsPreference, Profile};
use crate::proto::{
    self, FileFeatures, GamepadFeatures, GamepadRumble, Hello, Input, InputFeatures, MouseButton,
    Reply, Request, Session,
};
use crate::tailnet::{self, Path};
use crate::telemetry::SlidingMin;
use crate::telemetry::viewer::{QuicPathRaw, ViewerTelemetry};
use crate::{clipboard, framelink, gamepad, net, pacer, performance, transfer};

mod fullscreen_bar;
#[cfg(target_os = "linux")]
mod stats_border;
mod stats_hud;
mod system_keys;

pub use system_keys::SystemKeys;

#[derive(Clone)]
pub struct Options {
    pub device: String,
    pub port: u16,
    pub profile: Profile,
    /// Cap or leave automatic the `max_fps` the viewer asks for.
    pub fps: FpsPreference,
    pub decoder: Option<String>,
    pub view_only: bool,
    pub mic: bool,
    pub fullscreen: bool,
    pub route: Route,
    /// Contrast and color for this viewer.
    pub picture: media::Picture,
    /// Capture this monitor. `None` keeps the host's default: the whole X
    /// screen, or the capture element's own monitor.
    pub monitor: Option<u32>,
    /// When Alt+Tab, the Windows key and similar shortcuts go to the host.
    pub system_keys: SystemKeys,
}

/// Whether a desktop session should open in fullscreen. Game sessions start
/// fullscreen by default unless `--windowed` is passed; other modes start
/// windowed unless `--fullscreen` is passed.
pub(crate) fn default_fullscreen(profile: Profile, fullscreen: bool, windowed: bool) -> bool {
    fullscreen || (!windowed && profile == Profile::Game)
}

pub fn run(opts: Options) -> Result<()> {
    let _stream = crate::update::stream_guard().ok();
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // GStreamer draws into the window through X11, so use XWayland on Wayland.
        use winit::platform::x11::EventLoopBuilderExtX11;
        builder.with_x11();
    }
    let event_loop = builder.build().context(
        "a desktop connection needs a graphical session. Run `cl connect` from your desktop",
    )?;
    media::init()?;
    let routes: VecDeque<media::PlaybackRoute> =
        media::playback_routes(opts.decoder.as_deref())?.into();
    let route = routes
        .front()
        .context("no H.264 playback route found; install GStreamer's plugins (see README)")?;
    let decoder = route.decoder.as_str();

    let rt = crate::compact_runtime(2)?;
    let target = rt.block_on(locate(&opts.device, opts.port))?;
    if let Some(node) = target.node.as_ref().filter(|n| !n.is_self && n.online) {
        match node.path() {
            Path::Relay(region) => {
                log::warn!(
                    "Tailscale is relaying traffic to {} through {region}; expect extra delay. \
                     The relay cannot read the traffic. A direct path usually appears after a few seconds.",
                    node.short_name()
                );
                crate::events::emit(&crate::events::ChildEvent::SessionRelayed);
            }
            Path::Direct(_) => log::info!("direct Tailscale path to {}", node.short_name()),
            Path::Unknown => {}
        }
    }

    let profile = opts.profile.client_request();
    let mut max_fps = media::viewer_fps(decoder, profile, opts.fps);
    if opts.fps == FpsPreference::Auto
        && max_fps > profile.fps()
        && let Some(why) = crate::budget::Machine::here().with_screen().sixty_fps()
    {
        max_fps = profile.fps();
        log::info!("asking for {max_fps} fps, because {why}");
    }
    let viewer = proto::Viewer {
        max_fps,
        cursor: !opts.view_only,
    };
    let (conn, session, control, via, (features, input_features, media_features, gamepad_features)) =
        rt.block_on(connect(
            &target,
            profile,
            viewer,
            opts.route,
            opts.monitor,
            false,
            !opts.view_only,
        ))?;
    announce(&session, via, route);
    log::info!(
        "Ctrl+Alt+G captures or releases the mouse, Ctrl+Alt+F toggles fullscreen, Ctrl+Alt+M mutes, \
         Ctrl+Alt+I toggles microphone sharing, Ctrl+Alt+S toggles the stats HUD, \
         Ctrl+Alt+K switches whether Alt+Tab goes to the host, Ctrl+Alt+Q disconnects. \
         Drop files on the window to send them to the host's received-files folder"
    );

    let (clipboard_focus, focus) = watch::channel(false);
    attach_clipboard(&rt, control, focus, opts.view_only);

    let proxy = event_loop.create_proxy();
    rt.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = proxy.send_event(UserEvent::Ended("interrupted".into()));
        }
    });
    read_commands(event_loop.create_proxy());
    let video_size = Arc::new(AtomicU64::new(pack_size(session.width, session.height)));
    let capture = MouseCapture::new(session.profile, opts.view_only);
    let pace = GamePace::for_profile(session.profile);
    let fullscreen = opts.fullscreen;
    let system_keys = system_keys::Policy::new(opts.system_keys, opts.view_only);
    let key_grab = {
        let proxy = event_loop.create_proxy();
        system_keys::Grab::new(Arc::new(move |code, down| {
            let _ = proxy.send_event(UserEvent::SystemKey { code, down });
        }))
    };
    let mut app = App {
        rt,
        conn,
        session,
        via,
        features,
        input_features,
        media_features,
        gamepad_features,
        routes,
        proxy: event_loop.create_proxy(),
        window: None,
        media: None,
        teardown: None,
        playback_progress: None,
        input: None,
        gamepad: None,
        files: None,
        sending: 0,
        capture,
        pointer_on_picture: false,
        cursor_at: None,
        return_to: None,
        fullscreen,
        fullscreen_bar: fullscreen_bar::FullscreenBar::new(),
        stats_hud: stats_hud::StatsHud::new(),
        modifiers: ModifiersState::empty(),
        sent_shortcut_mods: ShortcutModifiers::default(),
        focused: false,
        system_keys,
        key_grab,
        video_size,
        scroll: (0.0, 0.0),
        motion: (0.0, 0.0),
        clipboard_focus,
        picture: opts.picture,
        opts,
        viewer,
        reconnecting: false,
        muted: false,
        microphone: Microphone::Off,
        mic_task: None,
        pointer: RemotePointer::default(),
        error: None,
        pace,
    };
    event_loop.run_app(&mut app)?;
    app.conn.close(0u32.into(), b"bye");
    let conn = app.conn.clone();
    app.rt.block_on(async move {
        let _ = tokio::time::timeout(Duration::from_secs(1), conn.closed()).await;
    });
    app.rt.shutdown_timeout(Duration::from_millis(200));
    match app.error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Maps a window position onto the picture inside it. `None` when `pos` is in
/// the bars that keep the picture's shape, so that motion is not pushed onto
/// the edge of the remote screen.
pub(crate) fn video_fraction(
    pos: PhysicalPosition<f64>,
    window: PhysicalSize<u32>,
    video_width: u32,
    video_height: u32,
) -> Option<(f32, f32)> {
    if window.width == 0 || window.height == 0 || video_width == 0 || video_height == 0 {
        return None;
    }
    let (vw, vh) = (f64::from(video_width), f64::from(video_height));
    let scale = (f64::from(window.width) / vw).min(f64::from(window.height) / vh);
    let (dw, dh) = (vw * scale, vh * scale);
    let x = (pos.x - (f64::from(window.width) - dw) / 2.0) / dw;
    let y = (pos.y - (f64::from(window.height) - dh) / 2.0) / dh;
    if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
        Some((x as f32, y as f32))
    } else {
        None
    }
}

/// Title suffix when this viewer is decoding or displaying in software, so a
/// slow picture has an explanation in the window title.
fn software_playback_note(decoder: &str, sink: &str) -> &'static str {
    match (
        media::is_software_decoder(decoder),
        media::is_software_sink(sink),
    ) {
        (true, true) => " — software decode & display",
        (true, false) => " — software decode",
        (false, true) => " — software display",
        (false, false) => "",
    }
}

fn announce(session: &Session, via: &str, route: &media::PlaybackRoute) {
    log::info!(
        "connected to {} ({}) over {via}: {}x{} at {} fps, {} profile, encoder {}, audio {}, decoder {}, sink {}",
        session.host.name,
        session.host.os,
        session.width,
        session.height,
        session.fps,
        session.profile,
        session.encoder,
        if session.audio { "on" } else { "off" },
        route.decoder,
        route.sink,
    );
    crate::events::emit(&crate::events::ChildEvent::SessionConnected {
        host: session.host.name.clone(),
        route: via.to_owned(),
        width: session.width,
        height: session.height,
        fps: session.fps,
        audio: session.audio,
    });
}

pub(crate) type Control = (quinn::SendStream, quinn::RecvStream);
pub(crate) type Connected = (
    quinn::Connection,
    Session,
    Control,
    &'static str,
    (
        FileFeatures,
        InputFeatures,
        proto::MediaFeatures,
        GamepadFeatures,
    ),
);

fn attach_clipboard(
    rt: &tokio::runtime::Runtime,
    control: Control,
    focus: watch::Receiver<bool>,
    view_only: bool,
) {
    if !view_only {
        let (mut send, mut recv) = control;
        rt.spawn(async move {
            let result = async {
                if let Some(proto::HostControl::ClipboardAvailable) =
                    proto::read_msg(&mut recv).await?
                {
                    let mut clipboard = clipboard::Sync::start(clipboard::Side::Viewer(focus))?;
                    proto::write_msg(&mut send, &proto::ClientControl::EnableClipboard).await?;
                    clipboard.exchange(&mut send, &mut recv).await?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = result {
                log::debug!("clipboard sync ended: {e:#}");
            }
        });
    }
}

async fn reconnect(opts: Options, viewer: proto::Viewer) -> Result<Connected> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let attempt = async {
                let target = locate(&opts.device, opts.port).await?;
                connect(
                    &target,
                    opts.profile.client_request(),
                    viewer,
                    opts.route,
                    opts.monitor,
                    false,
                    !opts.view_only,
                )
                .await
            };
            if let Ok(connected) = attempt.await {
                return connected;
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    })
    .await
    .context("the connection did not recover")
}

/// Where a host can be reached: over Tailscale, through a saved LAN pairing,
/// or both.
#[derive(Clone)]
pub(crate) struct Located {
    /// The host's Tailscale address, when Tailscale knows it.
    pub tailnet: Option<SocketAddr>,
    pub node: Option<tailnet::Node>,
    /// The LAN pairing saved the last time this computer paired with the host.
    pub saved: Option<SavedHost>,
    pub port: u16,
}

impl Located {
    /// The Tailscale address, for paths that can only use Tailscale.
    pub fn tailnet(&self) -> Result<SocketAddr> {
        self.tailnet.with_context(|| {
            let name = self.saved.as_ref().map_or("the host", |s| s.name.as_str());
            format!("Tailscale can't reach {name}, and it couldn't be reached over the LAN either")
        })
    }

    /// The name the host goes by on Tailscale.
    fn name(&self, fallback: &str) -> String {
        match (&self.node, &self.saved) {
            (Some(node), _) => node.short_name().to_string(),
            (None, Some(saved)) => saved.name.clone(),
            (None, None) => fallback.to_string(),
        }
    }
}

/// Finds `device` on Tailscale, or in the saved LAN pairings when Tailscale
/// isn't running or can't find it.
pub(crate) async fn locate(device: &str, port: u16) -> Result<Located> {
    let lookup_saved = || saved::find_host(device);
    match resolve(device, port).await {
        Ok((addr, node)) => {
            let saved = node
                .as_ref()
                .and_then(|n| saved::find_host(n.short_name()))
                .or_else(lookup_saved);
            Ok(Located {
                tailnet: Some(addr),
                node,
                saved,
                port,
            })
        }
        Err(e) => match lookup_saved() {
            Some(saved) => {
                log::info!("{e:#}; using the LAN pairing saved for {}", saved.name);
                Ok(Located {
                    tailnet: None,
                    node: None,
                    saved: Some(saved),
                    port,
                })
            }
            None => Err(e),
        },
    }
}

pub(crate) async fn resolve(
    device: &str,
    port: u16,
) -> Result<(SocketAddr, Option<tailnet::Node>)> {
    let status = tailnet::status().await?;
    let (node, ip) = match device.parse::<IpAddr>() {
        Ok(ip) => {
            if !tailnet::is_tailnet_ip(ip) {
                bail!(
                    "{ip} is not a Tailscale address; only devices on your tailnet can be reached"
                );
            }
            let node = status
                .by_ip(ip)
                .with_context(|| format!("{ip} is not a device on your tailnet"))?;
            (node, ip)
        }
        Err(_) => {
            let node = status.find(device).with_context(|| {
                let mut available: Vec<&str> =
                    status.hosts().map(tailnet::Node::short_name).collect();
                available.sort_unstable();
                available.dedup();
                if available.is_empty() {
                    format!("no device named `{device}` on your tailnet; `cl devices` lists them")
                } else {
                    format!(
                        "no device named `{device}` on your tailnet (available: {}); \
                             `cl devices` lists them",
                        available.join(", ")
                    )
                }
            })?;
            let ip = node
                .ipv4()
                .with_context(|| format!("{} has no Tailscale IPv4 address", node.short_name()))?;
            (node, ip)
        }
    };
    // The host checks that the viewer is one of its user's devices; the
    // viewer checks the same of the host before it sends input, clipboard
    // text or files, or saves a LAN pairing from it. WireGuard ties the
    // address to the device, so the address is enough.
    ensure!(
        status.owns(node),
        "{} is not one of your own devices (it is tagged or signed in as another \
         Tailscale user), so Computer Link won't connect to it",
        node.short_name()
    );
    if !node.online {
        log::warn!("Tailscale reports {} as offline", node.short_name());
    }
    Ok((SocketAddr::new(ip, port), Some(node.clone())))
}

/// Why [`open`] failed when nothing at the address answered.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoAnswer(pub SocketAddr);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no answer from {}; is `cl host` running there?", self.0)
    }
}

impl std::error::Error for NoAnswer {}

pub(crate) async fn open(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
) -> Result<quinn::Connection> {
    let connecting = endpoint.connect(addr, net::CERT_NAME)?;
    match tokio::time::timeout(Duration::from_secs(5), connecting).await {
        Err(_) => Err(NoAnswer(addr).into()),
        Ok(Err(quinn::ConnectionError::ConnectionClosed(c)))
            if c.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED =>
        {
            if tailnet::is_tailnet_ip(addr.ip()) {
                bail!(
                    "{addr} refused the connection; both devices must be signed in to Tailscale as the same user"
                );
            }
            bail!("{addr} refused the LAN connection");
        }
        Ok(r) => Ok(r?),
    }
}

/// `gentle_start` asks the host to start at a Wi-Fi bitrate whatever this
/// computer's own link is, for a viewer behind it on a slower one.
pub(crate) async fn connect(
    target: &Located,
    profile: Profile,
    viewer: proto::Viewer,
    route: Route,
    monitor: Option<u32>,
    gentle_start: bool,
    microphone: bool,
) -> Result<Connected> {
    let opened = crate::peer::open_target_route(target, route, Traffic::Desktop).await?;
    let request = match opened.ticket {
        Some(ticket) => Request::LanSession { profile, ticket },
        None => Request::Session { profile },
    };
    let conn = opened.conn;
    let via = opened.via;
    let link = proto::LinkHint {
        wireless: gentle_start
            || crate::traffic::hop_is_wireless(opened.endpoint.local_addr().ok().map(|a| a.ip())),
    };
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_session_hello(
        &mut send,
        request,
        viewer,
        proto::MediaFeatures { timings: true },
        link,
        proto::DisplayChoice { index: monitor },
        microphone,
    )
    .await?;
    let reply = tokio::time::timeout(
        Duration::from_secs(15),
        proto::read_accepted_reply(&mut recv),
    )
    .await
    .context("the host did not start streaming in time")??;
    match reply {
        Some(proto::AcceptedReply {
            reply: Reply::Accepted(session),
            files,
            input,
            media,
            gamepad,
        }) => Ok((
            conn,
            session,
            (send, recv),
            via,
            (files, input, media, gamepad),
        )),
        Some(proto::AcceptedReply {
            reply: Reply::Refused(why),
            ..
        }) if why == "already in a session" => bail!(
            "the host refused: already in a session \
             (update Computer Link on the host to support taking over active sessions)"
        ),
        Some(proto::AcceptedReply {
            reply: Reply::Refused(why),
            ..
        }) => bail!("the host refused: {why}"),
        _ => bail!("unexpected reply from the host"),
    }
}

/// One opened direct LAN connection with its bound local IP and auth credential.
pub(crate) struct OpenedLan {
    pub endpoint: quinn::Endpoint,
    pub conn: quinn::Connection,
    pub ticket: proto::LanTicket,
    pub local_ip: Ipv4Addr,
}

/// Opens a connection to the host on a shared LAN. Returns the LAN endpoint
/// too, so callers can wait for it to close cleanly, and the ticket or saved
/// key to redeem on the connection.
///
/// Tries the pairing saved last time first, so the LAN keeps working without
/// Tailscale. If it hasn't answered within [`LAN_HEAD_START`], also pairs over
/// Tailscale for a fresh ticket and the host's current addresses, and uses
/// whichever LAN connection opens first ([`race_lan`]).
pub(crate) async fn open_lan(
    tailnet: &quinn::Endpoint,
    target: &Located,
    traffic: Traffic,
    allow_tailscale_refresh: bool,
) -> Result<(quinn::Endpoint, quinn::Connection, proto::LanTicket)> {
    let mut opened =
        open_lan_paths(tailnet, target, traffic, false, allow_tailscale_refresh).await?;
    let first = opened.remove(0);
    Ok((first.endpoint, first.conn, first.ticket))
}

/// Opens up to two complementary direct LAN connections (for example wired
/// Ethernet and Wi-Fi simultaneously) for unthrottled file transfers. Falls
/// back to a single LAN connection when only one path is reachable or when the
/// host did not issue a reusable saved LAN key.
pub(crate) async fn open_lan_multi(
    tailnet: &quinn::Endpoint,
    target: &Located,
    traffic: Traffic,
    allow_tailscale_refresh: bool,
) -> Result<Vec<OpenedLan>> {
    open_lan_paths(tailnet, target, traffic, true, allow_tailscale_refresh).await
}

async fn open_lan_paths(
    tailnet: &quinn::Endpoint,
    target: &Located,
    traffic: Traffic,
    multipath: bool,
    allow_tailscale_refresh: bool,
) -> Result<Vec<OpenedLan>> {
    let (local, local_media) = lan::addresses_with_media();
    anyhow::ensure!(!local.is_empty(), "this computer has no LAN address");
    let port = target.port;
    let local = &local;
    let local_media = &local_media;
    let from_saved = |saved: SavedHost| async move {
        let conns = connect_lan_paths(
            local,
            local_media,
            &saved.addresses,
            &saved.wired_addresses,
            &saved.wifi_addresses,
            &saved.certificate,
            port,
            traffic,
            multipath,
        )
        .await?;
        anyhow::Ok(
            conns
                .into_iter()
                .map(|(local_ip, endpoint, conn)| OpenedLan {
                    endpoint,
                    conn,
                    ticket: saved.key,
                    local_ip,
                })
                .collect::<Vec<_>>(),
        )
    };
    let from_fresh =
        |(pair, access, media): (proto::LanPair, proto::LanAccess, proto::LanMedia)| async move {
            let allow_multi = multipath && access.key.is_some();
            let conns = connect_lan_paths(
                local,
                local_media,
                &pair.addresses,
                &media.wired,
                &media.wifi,
                &pair.certificate,
                port,
                traffic,
                allow_multi,
            )
            .await?;
            let mut out = Vec::with_capacity(conns.len());
            for (idx, (local_ip, endpoint, conn)) in conns.into_iter().enumerate() {
                let ticket = if idx == 0 {
                    pair.ticket
                } else {
                    access
                        .key
                        .expect("extra multipath connections require a saved LAN key")
                };
                out.push(OpenedLan {
                    endpoint,
                    conn,
                    ticket,
                    local_ip,
                });
            }
            anyhow::Ok(out)
        };

    let Some(saved) = &target.saved else {
        return from_fresh(pair_and_remember(tailnet, target).await?).await;
    };
    if target.tailnet.is_none() || !allow_tailscale_refresh {
        return from_saved(saved.clone()).await;
    }

    // If this computer has a wired Ethernet link up, Tailscale sees the peer
    // online, and the saved pairing only knows a non-wired (e.g. Wi-Fi) route,
    // probe a fresh Tailscale pairing concurrently with the saved LAN dial so a
    // newly connected Ethernet cable is discovered and preferred without
    // stalling offline/LAN-only setups or swallowing `NoAnswer`.
    let (local_wired, _) = lan::split_local_media(local, local_media);
    let peer_online_on_tailnet = target.node.as_ref().is_none_or(|n| n.online);
    let needs_wired_discovery = peer_online_on_tailnet
        && !local_wired.is_empty()
        && !lan::has_wired_route_with(
            local,
            local_media,
            &saved.addresses,
            &saved.wired_addresses,
            &saved.wifi_addresses,
        )
        && should_probe_wired_refresh(&saved.name, &local_wired);
    if needs_wired_discovery {
        let (saved_res, pair_res) = tokio::join!(
            from_saved(saved.clone()),
            tokio::time::timeout(WIRED_DISCOVERY_TIMEOUT, pair_and_remember(tailnet, target))
        );
        match (saved_res, pair_res) {
            (Ok(saved_conns), Ok(Ok(fresh))) => {
                let has_wired = lan::has_wired_route_with(
                    local,
                    local_media,
                    &fresh.0.addresses,
                    &fresh.2.wired,
                    &fresh.2.wifi,
                );
                if has_wired && let Ok(fresh_conns) = from_fresh(fresh).await {
                    for dropped in saved_conns {
                        close_endpoint_soon(dropped.endpoint, b"wired LAN path is preferred");
                    }
                    return Ok(fresh_conns);
                }
                return Ok(saved_conns);
            }
            (Ok(saved_conns), _) => return Ok(saved_conns),
            (Err(_), Ok(Ok(fresh))) => return from_fresh(fresh).await,
            (Err(_), Ok(Err(pair_err))) => return Err(pair_err),
            (Err(saved_err), Err(_)) => return Err(saved_err),
        }
    }

    // The host lists every LAN address it has, so once it answers without the
    // ones being tried, or with another certificate, the saved pairing can't.
    let local_pairs: Vec<(Ipv4Addr, u8)> = local.iter().map(|(_, ip, p)| (*ip, *p)).collect();
    let superseded = |(pair, _, _): &(proto::LanPair, proto::LanAccess, proto::LanMedia)| {
        pair.certificate != saved.certificate
            || !lan::routes(&local_pairs, &saved.addresses)
                .iter()
                .any(|(_, theirs)| pair.addresses.contains(theirs))
    };
    race_lan(
        from_saved(saved.clone()),
        LAN_HEAD_START,
        pair_and_remember(tailnet, target),
        superseded,
        from_fresh,
    )
    .await
}

const WIRED_REFRESH_COOLDOWN: Duration = Duration::from_secs(300);
const WIRED_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1200);

/// Limits fresh Tailscale pairings triggered to detect a newly attached wired
/// Ethernet cable to once per 5 minutes per peer for a given `local_wired` IP
/// set. Bounded to one entry per peer; plugging in a cable changes
/// `local_wired` and immediately bypasses the cooldown.
fn should_probe_wired_refresh(peer: &str, local_wired: &[Ipv4Addr]) -> bool {
    use std::sync::OnceLock;
    type RefreshMap = HashMap<String, (Vec<Ipv4Addr>, Instant)>;
    static LAST: OnceLock<Mutex<RefreshMap>> = OnceLock::new();
    let map = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap();
    let key = peer.to_ascii_lowercase();
    let now = Instant::now();
    if let Some((prev_ips, at)) = guard.get(&key)
        && prev_ips.as_slice() == local_wired
        && now.duration_since(*at) < WIRED_REFRESH_COOLDOWN
    {
        return false;
    }
    guard.insert(key, (local_wired.to_vec(), now));
    true
}

/// Closes a superseded QUIC endpoint and gives Quinn a short background drain
/// window so `CONNECTION_CLOSE` packets leave on the wire instead of leaving
/// half-open connections on the host.
fn close_endpoint_soon(endpoint: quinn::Endpoint, reason: &'static [u8]) {
    endpoint.close(0u32.into(), reason);
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(100), endpoint.wait_idle()).await;
    });
}

/// How long the saved LAN pairing gets before the client also pairs over
/// Tailscale. A LAN handshake takes two round trips, and [`LAN_GRACE`] can
/// follow it, so a working LAN connects without any pairing traffic.
const LAN_HEAD_START: Duration = Duration::from_millis(250);

/// Tries the `saved` LAN pairing alone for `head_start`, then alongside
/// `pair` and `dial`, and returns the first LAN connection to open. Dropping
/// the other attempt closes whatever it had opened. A failure on one side
/// waits for the other, unless the new pairing shows the saved one is
/// `superseded`. When both fail, returns why pairing did.
async fn race_lan<T, P, Dial>(
    saved: impl Future<Output = Result<T>>,
    head_start: Duration,
    pair: impl Future<Output = Result<P>>,
    superseded: impl Fn(&P) -> bool,
    dial: impl FnOnce(P) -> Dial,
) -> Result<T>
where
    Dial: Future<Output = Result<T>>,
{
    let mut saved = pin!(saved);
    let mut saved_failed = match tokio::time::timeout(head_start, &mut saved).await {
        Ok(Ok(opened)) => return Ok(opened),
        Ok(Err(e)) => {
            log::info!("the saved LAN pairing did not answer ({e:#}); pairing over Tailscale");
            true
        }
        Err(_) => {
            log::info!("the saved LAN pairing has not answered yet; also pairing over Tailscale");
            false
        }
    };
    let saved_is_old = AtomicBool::new(false);
    let mut fresh = pin!(async {
        let paired = pair.await?;
        saved_is_old.store(superseded(&paired), Ordering::Relaxed);
        dial(paired).await
    });
    loop {
        tokio::select! {
            biased;
            opened = &mut saved, if !saved_failed => match opened {
                Ok(opened) => return Ok(opened),
                Err(e) => {
                    log::info!("the saved LAN pairing did not answer ({e:#})");
                    saved_failed = true;
                }
            },
            opened = &mut fresh => match opened {
                Err(e) if !saved_failed && !saved_is_old.load(Ordering::Relaxed) => {
                    return saved.await.map_err(|saved| {
                        log::info!("the saved LAN pairing did not answer ({saved:#})");
                        e
                    });
                }
                opened => return opened,
            },
        }
    }
}

/// Pairs over Tailscale and saves the pairing for next time.
///
/// Dropping this before the host is asked abandons it. After that it finishes
/// in the background: the host has already issued a new key and keeps only the
/// last few per device, so losing its answers would wear out the saved one.
async fn pair_and_remember(
    tailnet: &quinn::Endpoint,
    target: &Located,
) -> Result<(proto::LanPair, proto::LanAccess, proto::LanMedia)> {
    let addr = target.tailnet()?;
    let conn = open_to_pair(tailnet, addr).await?;
    let target = target.clone();
    tokio::spawn(async move {
        let (pair, access, media) = ask_to_pair(conn).await?;
        let dns = target.node.as_ref().map(|n| n.dns().to_string());
        let name = target.name(&access.name);
        if let Some(host) = build_saved_host(
            name,
            dns.unwrap_or_default(),
            addr.ip(),
            &pair,
            &access,
            &media,
        ) {
            let known = target.saved.is_some();
            let save = tokio::task::spawn_blocking(move || {
                if known {
                    // Keeps the user's choice if they turn the pairing off meanwhile.
                    saved::refresh_host(host)
                } else {
                    saved::remember_host(host)
                }
            });
            if let Err(e) = save.await.context("saving LAN pairing panicked")? {
                log::warn!("could not save the LAN pairing: {e:#}");
            }
        }
        anyhow::Ok((pair, access, media))
    })
    .await
    .context("LAN pairing stopped")?
}

fn build_saved_host(
    name: String,
    dns: String,
    tailscale: IpAddr,
    pair: &proto::LanPair,
    access: &proto::LanAccess,
    media: &proto::LanMedia,
) -> Option<SavedHost> {
    let key = access.key?;
    Some(SavedHost {
        name,
        dns,
        os: access.os.clone(),
        tailscale: Some(tailscale),
        addresses: pair.addresses.clone(),
        wired_addresses: media.wired.clone(),
        wifi_addresses: media.wifi.clone(),
        certificate: pair.certificate.clone(),
        key,
        enabled: true,
    })
}

/// Pairs with a host over Tailscale and persists its LAN addresses, pinned
/// certificate, and long-lived key in `lan-hosts.json` so this computer can
/// connect locally on the same Wi-Fi without Tailscale.
///
/// When `preserve_enabled` is true, an existing disabled entry keeps its
/// `enabled = false` state while refreshing its addresses and key.
pub(crate) async fn pair_and_save_lan(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    node: Option<&tailnet::Node>,
    preserve_enabled: bool,
) -> Result<SavedHost> {
    let (pair, access, media) = pair_lan(endpoint, addr).await?;
    let name = node
        .map(|n| n.short_name().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| access.name.clone());
    let dns = node.map(|n| n.dns().to_string()).unwrap_or_default();
    let saved = build_saved_host(name, dns, addr.ip(), &pair, &access, &media)
        .context("the host did not issue a reusable LAN key; update Computer Link on the host")?;
    let to_save = saved.clone();
    tokio::task::spawn_blocking(move || {
        if preserve_enabled {
            saved::refresh_host(to_save)
        } else {
            saved::remember_host(to_save)
        }
    })
    .await
    .context("saving LAN pairing panicked")??;
    Ok(saved)
}

/// Stream priority for keyboard and mouse input. Higher goes first.
const INPUT_PRIORITY: i32 = 10;

/// How much longer the other LAN paths get once the first answers, so a
/// preferred path (wired Ethernet next to Wi-Fi) still wins when it answers a
/// little later.
const LAN_GRACE: Duration = Duration::from_millis(250);

/// Races a QUIC connection to every host address on a subnet this computer
/// shares, pinning `certificate`, and keeps the preferred one (wired Ethernet
/// over Wi-Fi, then lowest round-trip time) among those that answer within
/// [`LAN_GRACE`] of the first.
#[allow(clippy::too_many_arguments)]
async fn connect_lan(
    local: &[(String, Ipv4Addr, u8)],
    local_media: &HashMap<String, (Option<crate::traffic::Medium>, bool)>,
    addresses: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
    certificate: &[u8],
    port: u16,
    traffic: Traffic,
) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let mut kept = connect_lan_paths(
        local,
        local_media,
        addresses,
        remote_wired,
        remote_wifi,
        certificate,
        port,
        traffic,
        false,
    )
    .await?;
    let (_, endpoint, conn) = kept.remove(0);
    Ok((endpoint, conn))
}

/// Like [`connect_lan`], but when `multipath` is true keeps up to two
/// complementary LAN paths (for example wired Ethernet and Wi-Fi) so
/// unthrottled file transfers can use both simultaneously, with wired Ethernet
/// always first.
#[allow(clippy::too_many_arguments)]
async fn connect_lan_paths(
    local: &[(String, Ipv4Addr, u8)],
    local_media: &HashMap<String, (Option<crate::traffic::Medium>, bool)>,
    addresses: &[Ipv4Addr],
    remote_wired: &[Ipv4Addr],
    remote_wifi: &[Ipv4Addr],
    certificate: &[u8],
    port: u16,
    traffic: Traffic,
    multipath: bool,
) -> Result<Vec<(Ipv4Addr, quinn::Endpoint, quinn::Connection)>> {
    let routes = lan::routes_ranked_with(local, local_media, addresses, remote_wired, remote_wifi);
    anyhow::ensure!(
        !routes.is_empty(),
        "no shared LAN: the host is on {}",
        addresses
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut attempts = tokio::task::JoinSet::new();
    let mut pending_tiers: Vec<u8> = routes.iter().map(|r| r.tier).collect();
    for route in routes {
        let certificate = certificate.to_vec();
        let remote = SocketAddr::from((route.remote, port));
        let mine = route.local;
        let tier = route.tier;
        let medium = route.local_medium;
        attempts.spawn(async move {
            let outcome = async {
                let endpoint = net::lan_client(SocketAddr::from((mine, 0)), certificate, traffic)?;
                let connecting = endpoint.connect(remote, net::CERT_NAME)?;
                let conn = tokio::time::timeout(Duration::from_secs(2), connecting)
                    .await
                    .map_err(|_| anyhow!("no answer from {remote}"))??;
                anyhow::Ok((tier, medium, mine, remote, endpoint, conn))
            }
            .await;
            (tier, outcome)
        });
    }
    let opened = quickest_ranked(
        attempts,
        LAN_GRACE,
        &mut pending_tiers,
        !multipath,
        |(tier, _, _, _, _, conn)| (*tier, conn.rtt()),
    )
    .await
    .context("could not reach the host on the LAN; check its firewall allows UDP on the LAN")?;

    let keep_indices = if multipath && opened.len() > 1 {
        let candidates: Vec<(Ipv4Addr, Ipv4Addr, Option<crate::traffic::Medium>)> = opened
            .iter()
            .map(|(_, medium, mine, remote, _, _)| {
                let remote_ip = match remote.ip() {
                    std::net::IpAddr::V4(ip) => ip,
                    std::net::IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
                };
                (*mine, remote_ip, *medium)
            })
            .collect();
        select_multipath_indices(&candidates)
    } else {
        vec![0]
    };

    let mut kept = Vec::with_capacity(keep_indices.len());
    for (idx, (_, _, mine, remote, endpoint, conn)) in opened.into_iter().enumerate() {
        if keep_indices.contains(&idx) {
            log::info!(
                "direct LAN path from {mine} to {remote} ({} ms round trip)",
                conn.rtt().as_millis()
            );
            kept.push((mine, endpoint, conn));
        } else {
            log::info!("leaving the lower-priority LAN path from {mine} to {remote}");
            close_endpoint_soon(endpoint, b"another LAN path is preferred");
        }
    }
    Ok(kept)
}

/// Selects indices from RTT-sorted `(local_ip, remote_ip, medium)` LAN
/// candidates: always index 0 (the fastest path), plus at most one
/// complementary path on a different physical medium (e.g. Ethernet + Wi-Fi).
/// Prefers a distinct remote IP so both host NICs are utilized when available.
pub(crate) fn select_multipath_indices(
    candidates: &[(Ipv4Addr, Ipv4Addr, Option<crate::traffic::Medium>)],
) -> Vec<usize> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let (p_mine, p_theirs, p_medium) = candidates[0];
    let complementary = |m: Option<crate::traffic::Medium>| match (p_medium, m) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };

    // Pass 1: distinct local IP, distinct remote IP, and complementary medium
    // (or unknown medium on a distinct remote IP/subnet).
    if let Some(second) =
        candidates
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, &(mine, theirs, med))| {
                let distinct_endpoints = mine != p_mine && theirs != p_theirs;
                let media_ok = match (p_medium, med) {
                    (Some(a), Some(b)) => a != b,
                    _ => true,
                };
                (distinct_endpoints && media_ok).then_some(i)
            })
    {
        return vec![0, second];
    }

    // Pass 2: distinct local IP with known complementary medium (e.g. client
    // has both Ethernet and Wi-Fi on a router where the host has one NIC).
    if let Some(second) = candidates
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, &(mine, _, med))| (mine != p_mine && complementary(med)).then_some(i))
    {
        return vec![0, second];
    }

    vec![0]
}

/// Waits for the first attempt to succeed, then up to `grace` longer for the
/// rest, and returns every success sorted by `rank` (lowest first). When
/// `stop_when_unbeatable` is true, stops waiting early once no remaining
/// in-flight attempt can beat or tie the best opened `tier`.
async fn quickest_ranked<T: 'static, K: Ord>(
    mut attempts: tokio::task::JoinSet<(u8, Result<T>)>,
    grace: Duration,
    pending_tiers: &mut Vec<u8>,
    stop_when_unbeatable: bool,
    rank: impl Fn(&T) -> K,
) -> Result<Vec<T>> {
    let mut opened = Vec::new();
    let mut best_tier: Option<u8> = None;
    let mut last = anyhow!("no LAN route");
    let mut deadline = None;
    loop {
        let next = match deadline {
            None => attempts.join_next().await,
            Some(deadline) => match tokio::time::timeout_at(deadline, attempts.join_next()).await {
                Ok(next) => next,
                Err(_) => break,
            },
        };
        let Some(result) = next else { break };
        let Ok((tier, outcome)) = result else {
            continue;
        };
        if let Some(pos) = pending_tiers.iter().position(|&p| p == tier) {
            pending_tiers.swap_remove(pos);
        }
        match outcome {
            Ok(t) => {
                best_tier = Some(best_tier.map_or(tier, |b| b.min(tier)));
                opened.push(t);
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + grace);
            }
            Err(e) => {
                last = e;
            }
        }
        if stop_when_unbeatable
            && let Some(best) = best_tier
            && pending_tiers.iter().all(|&p| p > best)
        {
            break;
        }
    }
    if opened.is_empty() {
        return Err(last);
    }
    opened.sort_by_key(rank);
    Ok(opened)
}

/// Waits for the first attempt to succeed, then up to `grace` longer for the
/// rest, and returns every success with the lowest `rtt` first. Attempts still
/// running after that are cancelled. Fails with the last error when none succeed.
#[cfg(test)]
async fn quickest<T: 'static>(
    mut attempts: tokio::task::JoinSet<Result<T>>,
    grace: Duration,
    rtt: impl Fn(&T) -> Duration,
) -> Result<Vec<T>> {
    let mut opened = Vec::new();
    let mut last = anyhow!("no LAN route");
    let mut deadline = None;
    loop {
        let next = match deadline {
            None => attempts.join_next().await,
            Some(deadline) => match tokio::time::timeout_at(deadline, attempts.join_next()).await {
                Ok(next) => next,
                Err(_) => break,
            },
        };
        let Some(result) = next else { break };
        match result? {
            Ok(t) => {
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + grace);
                opened.push(t);
            }
            Err(e) => last = e,
        }
    }
    if opened.is_empty() {
        return Err(last);
    }
    opened.sort_by_key(rtt);
    Ok(opened)
}

async fn pair_lan(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
) -> Result<(proto::LanPair, proto::LanAccess, proto::LanMedia)> {
    ask_to_pair(open_to_pair(endpoint, addr).await?).await
}

async fn open_to_pair(endpoint: &quinn::Endpoint, addr: SocketAddr) -> Result<quinn::Connection> {
    open(endpoint, addr)
        .await
        .context("LAN pairing over Tailscale failed")
}

async fn ask_to_pair(
    conn: quinn::Connection,
) -> Result<(proto::LanPair, proto::LanAccess, proto::LanMedia)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Hello {
            version: proto::VERSION,
            request: Request::LanPair,
        },
    )
    .await?;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        proto::read_msg_with2::<Reply, proto::LanAccess, proto::LanMedia>(&mut recv),
    )
    .await
    .context("the host did not answer LAN pairing")?
    .context("LAN pairing failed; update Computer Link on the host")?;
    conn.close(0u32.into(), b"LAN pairing done");
    match response {
        Some((Reply::LanPair(pair), access, media)) => {
            lan::check_certificate(&pair.certificate)?;
            Ok((pair, access, media))
        }
        Some((Reply::Refused(reason), _, _)) => bail!("{reason}"),
        _ => bail!("the host does not support LAN sessions; update Computer Link on the host"),
    }
}

/// A host's answer to a probe.
pub struct Probed {
    pub info: proto::HostInfo,
    /// The git commit the host runs, `None` from older hosts.
    pub commit: Option<String>,
    pub can_update: bool,
    /// Monitors the host reported. Empty from a host that doesn't list them.
    pub displays: proto::HostDisplays,
    /// Host can arrange display topology (Choose Monitor).
    pub choose_monitor: bool,
    /// The interface label for a probe that used a saved LAN pairing.
    pub lan_label: Option<&'static str>,
}

/// Asks a host whether it's running and free, over the LAN with its saved
/// pairing, for when Tailscale can't reach it. With `peer`, the host's short
/// name, also swaps "Connect over" choices with it (`routes`).
pub async fn probe_lan(saved: &SavedHost, port: u16, peer: Option<&str>) -> Result<Probed> {
    let (local, local_media) = lan::addresses_with_media();
    let (endpoint, conn) = connect_lan(
        &local,
        &local_media,
        &saved.addresses,
        &saved.wired_addresses,
        &saved.wifi_addresses,
        &saved.certificate,
        port,
        Traffic::Desktop,
    )
    .await?;
    let reply = ask_probe(&conn, Request::LanProbe { key: saved.key }, peer)
        .await
        .map(|mut probed| {
            probed.lan_label = Some(crate::traffic::bound_link_label(&endpoint));
            probed
        });
    endpoint.close(0u32.into(), b"probe done");
    reply
}

/// Asks a host whether it's running and free. With `peer`, the host's short
/// name, also swaps "Connect over" choices with it (`routes`).
pub async fn probe(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    peer: Option<&str>,
) -> Result<Probed> {
    let conn = open(endpoint, addr).await?;
    ask_probe(&conn, Request::Probe, peer).await
}

async fn ask_probe(
    conn: &quinn::Connection,
    request: Request,
    peer: Option<&str>,
) -> Result<Probed> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let note = match peer {
        Some(peer) => {
            let peer = peer.to_owned();
            let choice = tokio::task::spawn_blocking(move || crate::routes::get(&peer))
                .await
                .ok()
                .flatten();
            Some(proto::RouteNote {
                choice: choice.map(crate::routes::Choice::for_wire),
            })
        }
        None => None,
    };
    proto::write_probe_hello(&mut send, request, note).await?;
    let reply = proto::read_probe_reply(&mut recv).await?;
    conn.close(0u32.into(), b"probe done");
    match reply {
        Some(proto::ProbeReply {
            reply: Reply::Info(info),
            build,
            route_note,
            can_update,
            displays,
            choose_monitor,
        }) => {
            if let Some(peer) = peer {
                crate::routes::exchange(peer.to_owned(), route_note.choice).await;
            }
            Ok(Probed {
                info,
                commit: build.commit,
                can_update,
                displays,
                choose_monitor,
                lan_label: None,
            })
        }
        Some(proto::ProbeReply {
            reply: Reply::Refused(why),
            ..
        }) => bail!(why),
        _ => bail!("unexpected reply"),
    }
}

#[derive(Debug)]
pub(crate) enum UpdateOutcome {
    Current,
    RestartPending,
    Installed(String),
}

pub(crate) async fn request_update(addr: SocketAddr) -> Result<UpdateOutcome> {
    request_update_within(addr, crate::update::REMOTE_REPLY_TIMEOUT).await
}

async fn request_update_within(addr: SocketAddr, wait: Duration) -> Result<UpdateOutcome> {
    let endpoint = net::client()?;
    let conn = open(&endpoint, addr).await?;
    let reply = tokio::time::timeout(wait, async {
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Update,
            },
        )
        .await?;
        send.finish()?;
        proto::read_msg_with::<Reply, bool>(&mut recv).await
    })
    .await;
    conn.close(0u32.into(), b"update request done");
    match reply {
        Ok(Ok(Some((Reply::Updated(Some(commit)), _)))) => Ok(UpdateOutcome::Installed(commit)),
        Ok(Ok(Some((Reply::Updated(None), true)))) => Ok(UpdateOutcome::RestartPending),
        Ok(Ok(Some((Reply::Updated(None), false)))) => Ok(UpdateOutcome::Current),
        Ok(Ok(Some((Reply::Refused(reason), _)))) => bail!("{reason}"),
        Ok(Ok(Some(_))) => bail!("the host sent an unexpected update reply"),
        Ok(Ok(None)) => bail!("the host closed the update stream before reporting a result"),
        Ok(Err(e)) => {
            Err(e.context("the update connection failed before the host reported a result"))
        }
        Err(_) => bail!(
            "the update request timed out after {} s. The host may still be updating",
            wait.as_secs()
        ),
    }
}

/// Why a program was not confirmed to have started on a host.
pub(crate) enum LaunchError {
    /// The host didn't start it.
    NotStarted(anyhow::Error),
    /// The host was asked, but its answer didn't arrive. Asking again could
    /// start the program twice.
    Unknown(anyhow::Error),
}

/// Asks a hosting peer to start a program on its interactive desktop.
pub(crate) async fn request_launch(
    addr: SocketAddr,
    program: String,
    args: Vec<String>,
) -> Result<(), LaunchError> {
    let endpoint = net::client().map_err(LaunchError::NotStarted)?;
    let conn = open(&endpoint, addr)
        .await
        .map_err(LaunchError::NotStarted)?;
    let reply = tokio::time::timeout(Duration::from_secs(15), async {
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Launch { program, args },
            },
        )
        .await?;
        send.finish()?;
        proto::read_msg::<Reply>(&mut recv).await
    })
    .await;
    conn.close(0u32.into(), b"launch request done");
    let unknown = match reply {
        Ok(Ok(Some(Reply::Launched))) => return Ok(()),
        Ok(Ok(Some(Reply::Refused(reason)))) => {
            return Err(LaunchError::NotStarted(anyhow::anyhow!("{reason}")));
        }
        Ok(Ok(Some(_))) => anyhow::anyhow!("the host sent an unexpected launch reply"),
        Ok(Ok(None)) => {
            anyhow::anyhow!("the host closed the launch stream before reporting a result")
        }
        Ok(Err(e)) => e.context("the launch connection failed before the host replied"),
        Err(_) => anyhow::anyhow!("the launch request timed out after 15 s"),
    };
    Err(LaunchError::Unknown(unknown))
}

/// A device on the tailnet that could run Computer Link, as `cl devices` lists it.
pub struct Device {
    pub name: String,
    pub os: String,
    pub address: Option<IpAddr>,
    pub online: bool,
    /// How Tailscale reaches it: direct, relayed or offline.
    pub path: String,
    /// Best shared LAN medium detected with this device (`ethernet`, `wifi`, or `lan`).
    pub lan_link: Option<&'static str>,
    /// Whether Computer Link is hosting there. `None` when the device is offline.
    pub app: Option<String>,
    /// The git commit its host runs, when it is hosting and reports one.
    pub commit: Option<String>,
}

/// `devices` as JSON, for `cl devices --json` and the MCP `list_devices` tool.
pub fn devices_json(devices: Vec<Device>) -> serde_json::Value {
    let list: Vec<_> = devices
        .into_iter()
        .map(|d| {
            let mut obj = serde_json::json!({
                "name": d.name,
                "os": d.os,
                "address": d.address.map(|ip| ip.to_string()),
                "online": d.online,
                "path": d.path,
                "computer_link": d.app.unwrap_or_else(|| "offline".into()),
                "commit": d.commit,
            });
            if let Some(link) = d.lan_link {
                obj["lan_link"] = serde_json::Value::String(link.to_owned());
            }
            obj
        })
        .collect();
    serde_json::json!({
        "this_computer_commit": crate::update::commit(),
        "devices": list,
    })
}

/// Lists this account's devices, online ones first, and asks each online
/// one whether it is hosting. A device with a saved LAN pairing is also asked
/// over the LAN when Tailscale can't reach it.
pub async fn survey(port: u16) -> Result<Vec<Device>> {
    survey_matching(port, |_| true).await
}

/// How long a survey stays after its last answer. That only has to be enough to
/// send the last close: a closed connection drains for up to 3 s, and a host
/// that misses the close drops the probe by itself.
const SURVEY_GOODBYE: Duration = Duration::from_millis(100);

/// Lets the endpoint send the closes still queued. `cl devices` runs on one
/// thread, so without this wait the last one would never go out.
async fn send_last_closes(endpoint: &quinn::Endpoint) {
    let _ = tokio::time::timeout(SURVEY_GOODBYE, endpoint.wait_idle()).await;
}

/// `survey`, but listing and asking only the devices whose short name
/// `wanted` accepts.
pub(crate) async fn survey_matching(
    port: u16,
    mut wanted: impl FnMut(&str) -> bool,
) -> Result<Vec<Device>> {
    let saved = tokio::task::spawn_blocking(saved::saved_hosts)
        .await
        .unwrap_or_default();
    let mut peers: Vec<tailnet::Node> = match tailnet::status().await {
        Ok(status) => status.hosts().cloned().collect(),
        // Hosts with a saved LAN pairing can still be reached without Tailscale.
        Err(e) if !saved.is_empty() => {
            log::warn!("{e:#}; listing only the computers paired for the LAN");
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    for host in &saved {
        if !peers.iter().any(|p| p.matches_name(&host.name)) {
            peers.push(host.node());
        }
    }
    peers.retain(|p| wanted(p.short_name()));
    peers.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.short_name().cmp(b.short_name()))
    });

    let endpoint = net::client()?;
    let probes: Vec<_> = peers
        .iter()
        .map(|p| {
            let endpoint = endpoint.clone();
            let addr = p
                .ipv4()
                .filter(|_| p.online)
                .map(|ip| SocketAddr::new(ip, port));
            let saved = saved.iter().find(|s| s.matches(p.short_name())).cloned();
            tokio::spawn(async move {
                let wait = Duration::from_secs(3);
                let tailnet = match addr {
                    Some(addr) => {
                        Some(tokio::time::timeout(wait, probe(&endpoint, addr, None)).await)
                    }
                    None => None,
                };
                if !matches!(tailnet, Some(Ok(Ok(_))))
                    && let Some(saved) = saved
                    && let Ok(Ok(p)) =
                        tokio::time::timeout(wait, probe_lan(&saved, port, None)).await
                {
                    let app = if p.info.busy {
                        "hosting, in a session (LAN only)"
                    } else {
                        "hosting, ready (LAN only)"
                    };
                    return (Some(app.to_string()), p.commit);
                }
                let Some(tailnet) = tailnet else {
                    return (None, None);
                };
                match tailnet {
                    Ok(Ok(p)) => {
                        let state = if p.info.busy {
                            "hosting, in a session"
                        } else {
                            "hosting, ready"
                        };
                        (Some(state.into()), p.commit)
                    }
                    Ok(Err(e)) => (Some(format!("not hosting ({e})")), None),
                    Err(_) => (Some("not hosting".into()), None),
                }
            })
        })
        .collect();
    let local_lan = lan::addresses();
    let mut devices = Vec::with_capacity(peers.len());
    for (p, probe) in peers.iter().zip(probes) {
        let (app, commit) = probe.await.context("probe task panicked")?;
        let lan_link = saved
            .iter()
            .find(|s| s.matches(p.short_name()))
            .and_then(|s| {
                lan::detected_lan_link(
                    &local_lan,
                    &s.addresses,
                    &s.wired_addresses,
                    &s.wifi_addresses,
                )
            });
        devices.push(Device {
            name: p.short_name().to_string(),
            os: p.os.clone(),
            address: p.ipv4(),
            online: p.online,
            path: if p.online {
                p.path().to_string()
            } else {
                "offline".to_string()
            },
            lan_link,
            app,
            commit,
        });
    }
    send_last_closes(&endpoint).await;
    Ok(devices)
}

/// Maps the host's timestamps onto this computer's clock, so audio and video
/// line up and (in the video profile) play at an even pace.
struct Playout {
    clock: gst::Clock,
    base: gst::ClockTime,
    /// Shared sliding-window minimum (local arrival - host timestamp) for A/V
    /// timeline alignment without unbounded clock-drift growth.
    shared: Mutex<SlidingMin>,
    /// Video-only sliding-window minimum so tiny audio datagrams don't skew
    /// reported video arrival jitter.
    video: Mutex<SlidingMin>,
    delay_ns: i64,
}

impl Playout {
    fn new(profile: Profile, fps: u32) -> Self {
        let clock = gst::SystemClock::obtain();
        let base = clock.time();
        Self {
            clock,
            base,
            shared: Mutex::new(SlidingMin::default()),
            video: Mutex::new(SlidingMin::default()),
            delay_ns: profile.viewer_playback_at(fps).playout_delay_ms as i64 * 1_000_000,
        }
    }

    fn attach(&self, pipe: &Pipe) {
        pipe.pipeline.use_clock(Some(&self.clock));
        pipe.pipeline.set_start_time(gst::ClockTime::NONE);
        pipe.pipeline.set_base_time(self.base);
    }

    /// Presentation time for an audio packet.
    fn stamp_audio(&self, host_us: u64) -> gst::ClockTime {
        let now_ns = self.clock.time().nseconds();
        let host = host_us as i64 * 1000;
        let offset = now_ns as i64 - host;
        let best = self.shared.lock().unwrap().add(now_ns, offset);
        let pts = host + best + self.delay_ns - self.base.nseconds() as i64;
        gst::ClockTime::from_nseconds(pts.max(0) as u64)
    }

    /// Returns the presentation time and how late this video frame arrived
    /// compared with the fastest recent video frame.
    fn stamp_video(&self, host_us: u64) -> (gst::ClockTime, u64) {
        let now_ns = self.clock.time().nseconds();
        let host = host_us as i64 * 1000;
        let offset = now_ns as i64 - host;
        let best = self.shared.lock().unwrap().add(now_ns, offset);
        let video_best = self.video.lock().unwrap().add(now_ns, offset);
        let pts = host + best + self.delay_ns - self.base.nseconds() as i64;
        (
            gst::ClockTime::from_nseconds(pts.max(0) as u64),
            offset.saturating_sub(video_best).max(0) as u64,
        )
    }
}

fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Tracks which Ctrl/Alt keys were forwarded to the host so local `Ctrl+Alt+*`
/// shortcuts immediately release them on the host instead of leaving modifiers
/// held down in-game.
#[derive(Default)]
struct ShortcutModifiers {
    held: [bool; 4],
}

impl ShortcutModifiers {
    const KEYS: [KeyCode; 4] = [
        KeyCode::ControlLeft,
        KeyCode::ControlRight,
        KeyCode::AltLeft,
        KeyCode::AltRight,
    ];

    fn index(code: KeyCode) -> Option<usize> {
        Self::KEYS.iter().position(|&k| k == code)
    }

    /// Records a physical key transition. Returns `false` if this key-up was
    /// already synthesized when a local shortcut fired.
    fn observe(&mut self, code: KeyCode, down: bool) -> bool {
        let Some(i) = Self::index(code) else {
            return true;
        };
        if down {
            self.held[i] = true;
            true
        } else if self.held[i] {
            self.held[i] = false;
            true
        } else {
            false
        }
    }

    /// Returns the modifier keys currently held on the host and marks them released.
    fn take_held(&mut self) -> Vec<KeyCode> {
        let mut out = Vec::new();
        for (i, &code) in Self::KEYS.iter().enumerate() {
            if std::mem::take(&mut self.held[i]) {
                out.push(code);
            }
        }
        out
    }

    fn clear(&mut self) {
        self.held = [false; 4];
    }
}

struct ClientMedia {
    _video: Pipe,
    _audio: Option<Pipe>,
    /// The audio pipeline's `volume` element, for muting.
    volume: Option<gst::Element>,
    overlay: gstreamer_video::VideoOverlay,
    #[cfg(target_os = "linux")]
    stats_border: Option<stats_border::StatsBorder>,
    /// Kept so the X11 stats border can be created the first time the HUD opens.
    #[cfg(target_os = "linux")]
    stats_border_parts: Option<(u32, gst::Element)>,
}

#[cfg(target_os = "linux")]
impl ClientMedia {
    fn ensure_stats_border(&mut self, proxy: EventLoopProxy<UserEvent>, id: usize) {
        if self.stats_border.is_some() {
            return;
        }
        let Some((parent, sink)) = self.stats_border_parts.as_ref() else {
            return;
        };
        match stats_border::StatsBorder::new(*parent, sink, move || {
            let _ = proxy.send_event(UserEvent::StatsSample(id, None));
        }) {
            Ok(border) => self.stats_border = Some(border),
            Err(e) => log::debug!("could not show stats in the video border: {e:#}"),
        }
    }

    fn update_stats_border(
        &mut self,
        size: PhysicalSize<u32>,
        sample: Option<performance::Sample>,
    ) {
        if let Some(border) = &mut self.stats_border
            && let Err(e) = border.update(size, sample)
        {
            log::debug!("could not update stats in the video border: {e:#}");
            self.stats_border = None;
        }
    }

    fn hide_stats_border(&mut self) {
        if let Some(border) = &mut self.stats_border
            && let Err(e) = border.hide()
        {
            log::debug!("could not hide stats in the video border: {e:#}");
            self.stats_border = None;
        }
    }
}

#[derive(Debug)]
enum UserEvent {
    Ended(String),
    StreamEnded(usize, String),
    PlaybackFailed(usize, String),
    Reconnected(Box<Result<Connected>>),
    /// A dropped file was sent or failed.
    FileDone(usize),
    /// Mute (`Some(true)`), unmute or toggle (`None`) the sound.
    Mute(Option<bool>),
    ShareMic(bool),
    ToggleStats,
    ToggleCapture,
    ToggleFullscreen,
    ToggleSystemKeys,
    MicStatus(tokio::task::Id, Microphone),
    /// Contrast and color from the launcher, applied on the video sink.
    Picture(media::Picture),
    /// Bring this session's window forward at the launcher's request.
    Show(Option<u32>),
    /// The host's pointer changed shape.
    Pointer(usize, proto::Cursor),
    /// A 5-second streaming stats snapshot (or `None` when video caps changed).
    StatsSample(usize, Option<performance::Sample>),
    /// A system shortcut key (Alt+Tab's Tab, the Windows key, …) taken from
    /// the local desktop for the host.
    SystemKey {
        code: KeyCode,
        down: bool,
    },
}

/// The host's pointer, drawn as this window's cursor when the host sends its
/// shapes, so it moves without waiting for video.
#[derive(Default)]
struct RemotePointer {
    /// Shapes received so far, `None` for a hidden pointer.
    shapes: HashMap<u64, Option<CustomCursor>>,
    current: Option<u64>,
    /// The host sends shapes and leaves its pointer out of the video.
    forwarded: bool,
}

fn command_event(line: &str) -> Option<UserEvent> {
    match line.trim() {
        "quit" => Some(UserEvent::Ended("closed".into())),
        "mute" => Some(UserEvent::Mute(Some(true))),
        "unmute" => Some(UserEvent::Mute(Some(false))),
        "mic-on" => Some(UserEvent::ShareMic(true)),
        "mic-off" => Some(UserEvent::ShareMic(false)),
        "toggle-stats" => Some(UserEvent::ToggleStats),
        "toggle-capture" => Some(UserEvent::ToggleCapture),
        "toggle-fullscreen" => Some(UserEvent::ToggleFullscreen),
        "toggle-system-keys" => Some(UserEvent::ToggleSystemKeys),
        "toggle-mute" => Some(UserEvent::Mute(None)),
        "show" => Some(UserEvent::Show(None)),
        other => {
            if let Some(picture) = media::Picture::from_command(other) {
                Some(UserEvent::Picture(picture))
            } else {
                other
                    .strip_prefix("show ")
                    .and_then(|id| id.parse::<u32>().ok())
                    .map(|xid| UserEvent::Show(Some(xid)))
            }
        }
    }
}

/// Reads commands from the launcher, one per line on stdin. A terminal's
/// stdin is left alone.
fn read_commands(proxy: EventLoopProxy<UserEvent>) {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        return;
    }
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Some(event) = command_event(&line) else {
                log::debug!("unknown command {line:?}");
                continue;
            };
            if proxy.send_event(event).is_err() {
                return;
            }
        }
    });
}

type PlaybackWatch = Arc<Mutex<PlaybackProgress>>;

/// A network gap or a frame reaching the video sink resets the stall clock.
#[derive(Default)]
struct PlaybackProgress {
    input_since: Option<Instant>,
    last_input: Option<Instant>,
    produced_output: bool,
}

impl PlaybackProgress {
    fn input(&mut self, now: Instant) -> bool {
        if self
            .last_input
            .is_some_and(|last| now - last > Duration::from_secs(2))
        {
            self.input_since = None;
        }
        self.last_input = Some(now);
        now - *self.input_since.get_or_insert(now) >= Duration::from_secs(8)
    }

    fn output(&mut self) {
        self.input_since = None;
        self.produced_output = true;
    }

    fn has_output(&self) -> bool {
        self.produced_output
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlaybackRecovery {
    /// Switched from `failed` to `routes[0]`.
    Fallback { failed: media::PlaybackRoute },
    /// Stay on the last route and retry because it had already produced
    /// frames before hitting a transient error.
    RetryCurrent,
    /// No fallback left and the last route failed before producing a frame.
    GiveUp,
}

/// Decides how to recover from a playback error or stall on `routes[0]`.
fn advance_playback_route(
    routes: &mut VecDeque<media::PlaybackRoute>,
    had_output: bool,
) -> PlaybackRecovery {
    if routes.len() > 1 {
        let failed = routes.pop_front().unwrap();
        // If a hardware decoder was already working and then failed/stalled
        // mid-session (e.g. GPU overloaded or out of VRAM), skip any other
        // hardware decoders on the same GPU and jump straight to software.
        if had_output
            && !media::is_software_decoder(&failed.decoder)
            && routes
                .iter()
                .any(|r| media::is_software_decoder(&r.decoder))
        {
            while routes.len() > 1 && !media::is_software_decoder(&routes[0].decoder) {
                routes.pop_front();
            }
        }
        PlaybackRecovery::Fallback { failed }
    } else if had_output {
        PlaybackRecovery::RetryCurrent
    } else {
        PlaybackRecovery::GiveUp
    }
}

#[derive(Debug)]
struct PlaybackStalled;

impl std::fmt::Display for PlaybackStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video data arrived for 8 s without a picture reaching the video sink")
    }
}

impl std::error::Error for PlaybackStalled {}

/// Tracks whether this session wants relative mouse capture (automatic in
/// interactive `Game` mode, toggled with `Ctrl+Alt+G`) separately from whether
/// the OS cursor grab is currently active.
///
/// When the host forwards its pointer shapes, a Game session follows the
/// host's pointer: it captures while the host hides its pointer (a game aiming
/// with the mouse) and releases while it shows (menus, the desktop), so the
/// pointer can leave the window. `Ctrl+Alt+G` overrides that until the host's
/// pointer next appears or disappears. Hosts that don't forward shapes keep
/// Game capture on from the start.
///
/// Separating intent from active grab lets Game sessions release the pointer on
/// focus loss (such as Alt+Tab or a macOS fullscreen Space transition) and
/// re-capture automatically on focus regain, while keeping `MouseAbs` off the
/// wire whenever capture is active or waiting for the window to map.
struct MouseCapture {
    auto_capture: bool,
    view_only: bool,
    want: bool,
    active: bool,
    focused: bool,
    /// Whether the host's pointer was last hidden, once a shape has arrived.
    host_hidden: Option<bool>,
}

impl MouseCapture {
    fn new(profile: Profile, view_only: bool) -> Self {
        let auto_capture = profile == Profile::Game && !view_only;
        Self {
            auto_capture,
            view_only,
            want: auto_capture,
            active: false,
            focused: false,
            host_hidden: None,
        }
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn wants_capture(&self) -> bool {
        self.want && !self.view_only
    }

    /// Whether `CursorMoved` may send `Input::MouseAbs`. Suppressed while
    /// capture is active or pending so FPS games never receive an absolute jump
    /// that causes rapid camera spinning.
    fn allow_absolute(&self) -> bool {
        !self.active && !self.wants_capture()
    }

    /// Whether `DeviceEvent::MouseMotion` may send `Input::MouseRel`.
    fn allow_relative(&self) -> bool {
        self.active && self.focused && !self.view_only
    }

    /// Handles a manual `Ctrl+Alt+G` toggle. Returns the desired grab state if
    /// capture is allowed in this session.
    fn toggle(&mut self) -> Option<bool> {
        if self.view_only {
            return None;
        }
        self.want = !self.want;
        Some(self.want)
    }

    /// Records window focus changes. Returns whether the OS grab should be
    /// engaged (`Some(true)`), released (`Some(false)`), or left unchanged.
    fn set_focused(&mut self, focused: bool) -> Option<bool> {
        self.focused = focused;
        if !focused {
            if !self.auto_capture {
                self.want = false;
            }
            return self.active.then_some(false);
        }
        (self.wants_capture() && !self.active).then_some(true)
    }

    /// Whether a pending capture should be retried (e.g. after the window maps
    /// on X11 or finishes a fullscreen transition).
    fn should_retry_grab(&self, reconnecting: bool) -> bool {
        !reconnecting && self.focused && self.wants_capture() && !self.active
    }

    fn can_grab(&self, reconnecting: bool) -> bool {
        !reconnecting && !self.view_only && self.focused
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    /// Records whether the host's pointer is hidden. In a Game session a change
    /// makes capture follow it; returns whether the capture intent changed.
    fn host_pointer(&mut self, hidden: bool) -> bool {
        if !self.auto_capture || self.host_hidden == Some(hidden) {
            return false;
        }
        self.host_hidden = Some(hidden);
        let changed = self.want != hidden;
        self.want = hidden;
        changed
    }

    /// Forgets the host's pointer state, for a new connection.
    fn forget_host_pointer(&mut self) {
        self.host_hidden = None;
    }
}

/// While `steady` is set, mouse events are not combined into one per display
/// refresh. The first call remembers `currently` and asks for every event.
/// Clearing `steady` restores that remembered value. A second call either way
/// changes nothing.
fn next_coalescing(saved: &mut Option<bool>, currently: bool, steady: bool) -> Option<bool> {
    if steady {
        if saved.is_none() {
            *saved = Some(currently);
            Some(false)
        } else {
            None
        }
    } else {
        saved.take()
    }
}

/// Game sessions on macOS keep the process on a latency-critical timer cadence,
/// and stop combining mouse motion while the pointer is captured.
struct GamePace {
    #[cfg(target_os = "macos")]
    activity: Option<
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
    >,
    coalescing: Option<bool>,
}

impl GamePace {
    fn for_profile(profile: Profile) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = profile;
        Self {
            #[cfg(target_os = "macos")]
            activity: (profile == Profile::Game).then(start_game_activity),
            coalescing: None,
        }
    }

    fn set_pointer_steady(&mut self, steady: bool) {
        #[cfg(target_os = "macos")]
        let currently = objc2_app_kit::NSEvent::isMouseCoalescingEnabled();
        #[cfg(not(target_os = "macos"))]
        let currently = true;
        if let Some(value) = next_coalescing(&mut self.coalescing, currently, steady) {
            #[cfg(target_os = "macos")]
            objc2_app_kit::NSEvent::setMouseCoalescingEnabled(value);
            #[cfg(not(target_os = "macos"))]
            let _ = value;
        }
    }
}

#[cfg(target_os = "macos")]
fn start_game_activity()
-> objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>> {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
    let reason = NSString::from_str("Computer Link game session");
    NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInteractive | NSActivityOptions::IdleDisplaySleepDisabled,
        &reason,
    )
}

#[cfg(target_os = "macos")]
impl Drop for GamePace {
    fn drop(&mut self) {
        self.set_pointer_steady(false);
        if let Some(activity) = self.activity.take() {
            // SAFETY: `activity` is the token `beginActivityWithOptions` returned.
            unsafe { objc2_foundation::NSProcessInfo::processInfo().endActivity(&activity) };
        }
    }
}

/// Accumulates fractional relative pointer deltas and returns whole-unit steps
/// to send as `Input::MouseRel`, ignoring non-finite values.
fn accumulate_relative_motion(pending: &mut (f64, f64), delta: (f64, f64)) -> Option<(i32, i32)> {
    if !delta.0.is_finite() || !delta.1.is_finite() {
        return None;
    }
    pending.0 += delta.0;
    pending.1 += delta.1;
    let (dx, dy) = (pending.0.trunc(), pending.1.trunc());
    pending.0 -= dx;
    pending.1 -= dy;
    if dx != 0.0 || dy != 0.0 {
        Some((dx as i32, dy as i32))
    } else {
        None
    }
}

/// Moves the local pointer to the center of `window` before locking it so
/// Windows `ClipCursor` and macOS `CGAssociateMouseAndMouseCursorPosition`
/// never freeze the pointer outside the viewer window.
fn center_cursor(window: &Window) {
    let size = window.inner_size();
    if size.width > 0 && size.height > 0 {
        let center =
            PhysicalPosition::new(f64::from(size.width) / 2.0, f64::from(size.height) / 2.0);
        let _ = window.set_cursor_position(center);
    }
}

struct App {
    rt: tokio::runtime::Runtime,
    conn: quinn::Connection,
    session: Session,
    via: &'static str,
    /// What the host supports for files dropped on the window.
    features: FileFeatures,
    /// What input extensions the host supports (e.g. `Input::Text`).
    input_features: InputFeatures,
    /// Whether the host appends its stage times to video frames.
    media_features: proto::MediaFeatures,
    /// Whether the host supports virtual game controllers and rumble.
    gamepad_features: GamepadFeatures,
    routes: VecDeque<media::PlaybackRoute>,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    media: Option<ClientMedia>,
    /// Background thread tearing down the previous pipeline during reconnect
    /// so a stalled GPU driver cannot freeze the event loop.
    teardown: Option<std::thread::JoinHandle<()>>,
    /// Tracks whether the active video pipeline has produced frames and
    /// whether it has stalled.
    playback_progress: Option<PlaybackWatch>,
    input: Option<mpsc::UnboundedSender<Input>>,
    gamepad: Option<gamepad::ClientReader>,
    files: Option<mpsc::UnboundedSender<PathBuf>>,
    /// Dropped files not yet sent.
    sending: usize,
    capture: MouseCapture,
    /// Whether the last absolute pointer position was on the picture, not the
    /// black bars. Presses in the bars are ignored.
    pointer_on_picture: bool,
    /// Where the local pointer last was in the window while uncaptured, or
    /// `None` once it has left the window.
    cursor_at: Option<PhysicalPosition<f64>>,
    /// Where to put the local pointer back when capture that followed the
    /// host's hidden pointer ends.
    return_to: Option<PhysicalPosition<f64>>,
    fullscreen: bool,
    fullscreen_bar: fullscreen_bar::FullscreenBar,
    stats_hud: stats_hud::StatsHud,
    modifiers: ModifiersState,
    sent_shortcut_mods: ShortcutModifiers,
    /// Whether the session window has keyboard focus.
    focused: bool,
    /// When to take Alt+Tab and similar shortcuts from the local desktop.
    system_keys: system_keys::Policy,
    key_grab: system_keys::Grab,
    /// Current negotiated video size (`(width << 32) | height`), updated from
    /// sink caps so `to_host` follows mid-session host resolution changes.
    video_size: Arc<AtomicU64>,
    scroll: (f64, f64),
    motion: (f64, f64),
    clipboard_focus: watch::Sender<bool>,
    picture: media::Picture,
    opts: Options,
    viewer: proto::Viewer,
    reconnecting: bool,
    muted: bool,
    microphone: Microphone,
    mic_task: Option<tokio::task::JoinHandle<()>>,
    pointer: RemotePointer,
    error: Option<anyhow::Error>,
    /// Keeps Game-mode scheduling and captured mouse motion on a steady cadence.
    pace: GamePace,
}

impl App {
    fn route(&self) -> &media::PlaybackRoute {
        &self.routes[0]
    }

    fn decoder(&self) -> &str {
        &self.routes[0].decoder
    }

    fn sink(&self) -> &str {
        &self.routes[0].sink
    }

    fn start_media_teardown(&mut self) {
        self.finish_media_teardown();
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let Some(mut media) = self.media.take() else {
            return;
        };
        #[cfg(target_os = "linux")]
        {
            // Close the X11 border subwindow on the UI thread; only the
            // GStreamer pipelines need off-thread teardown.
            media.stats_border = None;
            media.stats_border_parts = None;
        }
        let ClientMedia {
            _video,
            _audio,
            volume,
            overlay,
            ..
        } = media;
        self.teardown = Some(std::thread::spawn(move || {
            drop(volume);
            drop(overlay);
            drop(_audio);
            drop(_video);
        }));
    }

    fn finish_media_teardown(&mut self) {
        if let Some(handle) = self.teardown.take() {
            let _ = handle.join();
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, e: anyhow::Error) {
        self.set_captured(false);
        self.conn.close(1u32.into(), b"client error");
        self.error = Some(e);
        event_loop.exit();
    }

    fn send(&self, msg: Input) {
        if self.opts.view_only {
            return;
        }
        if let Some(tx) = &self.input {
            let _ = tx.send(msg);
        }
    }

    fn start(&mut self, window: &Window) -> Result<()> {
        let handle = match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(h) => h.window as usize,
            RawWindowHandle::Xcb(h) => h.window.get() as usize,
            RawWindowHandle::Win32(h) => h.hwnd.get() as usize,
            RawWindowHandle::AppKit(h) => h.ns_view.as_ptr() as usize,
            other => bail!("unsupported window system: {other:?}"),
        };

        let profile = self.session.profile;
        let playout = Arc::new(Playout::new(profile, self.session.fps));
        let telemetry = ViewerTelemetry::new();

        let mut video = Pipe::parse(&media::client_video_with_sink(
            self.decoder(),
            self.sink(),
            profile,
        ))?;
        media::configure_client_video(&video, profile, self.session.fps, self.picture)?;
        playout.attach(&video);
        let sink = video.get("sink")?;
        let sink_pad = sink
            .static_pad("sink")
            .context("video sink has no input pad")?;
        self.video_size.store(
            pack_size(self.session.width, self.session.height),
            Ordering::Relaxed,
        );
        {
            // Watch the decoder's output pad when available so a software
            // `videoscale` before `ximagesink` does not replace the host's
            // decoded resolution with the scaled window size.
            let size_pad = video
                .get("dec")
                .ok()
                .and_then(|dec| dec.static_pad("src"))
                .unwrap_or_else(|| sink_pad.clone());
            let video_size = self.video_size.clone();
            size_pad.connect_notify(Some("caps"), move |pad, _| {
                if let Some(caps) = pad.current_caps()
                    && let Ok(info) = gstreamer_video::VideoInfo::from_caps(&caps)
                {
                    video_size.store(pack_size(info.width(), info.height()), Ordering::Relaxed);
                }
            });
        }
        let progress = PlaybackWatch::default();
        self.playback_progress = Some(progress.clone());
        {
            let progress = progress.clone();
            sink_pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, _| {
                    progress.lock().unwrap().output();
                    gst::PadProbeReturn::Ok
                },
            );
        }
        // Only treat an 8 s stall as fatal when another playback route exists;
        // on the last fallback route, staying connected lets the stream resume
        // once a transient CPU/GPU spike passes.
        let stall_watch = (self.routes.len() > 1).then_some(progress);
        // Decode time: from handing a frame to the pipeline until its picture
        // reaches the sink.
        {
            let telemetry = telemetry.clone();
            sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
                    telemetry.decoded(pts.nseconds(), Instant::now());
                }
                gst::PadProbeReturn::Ok
            });
        }
        let id = self.conn.stable_id();
        // Defer the X11 stats border until Ctrl+Alt+S; an idle session should not
        // open an extra window for HUD text that starts hidden.
        #[cfg(target_os = "linux")]
        let stats_border_parts = x11_window_id(window)
            .ok()
            .map(|parent| (parent, sink.clone()));
        let overlay = sink
            .dynamic_cast::<gstreamer_video::VideoOverlay>()
            .map_err(|_| anyhow!("video sink cannot draw into a window"))?;
        // Keep keyboard and mouse events on winit's window across all video
        // sinks (including Windows d3d11videosink/d3dvideosink and macOS
        // osxvideosink, which do not expose a `handle-events` property).
        overlay.handle_events(false);
        // SAFETY: the window outlives the pipeline; both are dropped together
        // when the session ends, pipeline first.
        unsafe { overlay.set_window_handle(handle) };
        let video_src = appsrc(&video)?;
        let proxy = self.proxy.clone();
        video.start("video", move |e| {
            let _ = proxy.send_event(UserEvent::PlaybackFailed(id, e));
        })?;
        overlay.handle_events(false);
        ensure_windows_keyboard_focus(window);

        let audio: Option<Pipe> = if self.session.audio {
            match start_audio(profile, &playout) {
                Ok((pipe, src)) => {
                    self.rt.spawn(receive_audio(
                        self.conn.clone(),
                        src,
                        playout.clone(),
                        telemetry.clone(),
                        profile,
                    ));
                    Some(pipe)
                }
                Err(e) => {
                    log::warn!("no audio playback: {e:#}");
                    crate::events::emit(&crate::events::ChildEvent::SessionAudioUnavailable);
                    None
                }
            }
        } else {
            None
        };

        let (tx, rx) = mpsc::unbounded_channel();
        self.input = Some(tx.clone());
        self.rt.spawn(send_input(self.conn.clone(), rx));

        let mut rumble_tx = None;
        self.gamepad = None;
        if profile == Profile::Game && !self.opts.view_only {
            if self.gamepad_features.supported {
                let (r_tx, r_rx) = mpsc::unbounded_channel();
                match gamepad::ClientReader::start(tx, self.clipboard_focus.subscribe(), r_rx) {
                    Ok(reader) => {
                        self.gamepad = Some(reader);
                        if self.gamepad_features.rumble {
                            rumble_tx = Some(r_tx);
                        }
                    }
                    Err(e) => log::warn!("game controller input unavailable: {e:#}"),
                }
            } else if self.session.host.os.eq_ignore_ascii_case("macos") {
                log::info!(
                    "game controller forwarding unavailable: macOS hosts cannot create virtual controllers"
                );
            } else {
                log::info!(
                    "game controller forwarding unavailable: host does not support virtual controllers (run `cl config` on the host)"
                );
            }
        }

        let proxy = self.proxy.clone();
        let conn = self.conn.clone();
        let rx_telemetry = telemetry.clone();
        // A view-only viewer doesn't ask for pointer shapes.
        let pointer = (!self.opts.view_only).then(|| self.proxy.clone());
        let timings = self.media_features.timings;
        self.rt.spawn(async move {
            let received = receive_video(
                conn,
                video_src,
                playout,
                rx_telemetry,
                timings,
                pointer,
                rumble_tx,
                stall_watch,
                profile,
            );
            let event = match received.await {
                Ok(()) => UserEvent::StreamEnded(id, "the host ended the session".into()),
                Err(e) if e.is::<gst::FlowError>() || e.is::<PlaybackStalled>() => {
                    UserEvent::PlaybackFailed(id, format!("{e:#}"))
                }
                Err(e) => UserEvent::StreamEnded(id, format!("{e:#}")),
            };
            let _ = proxy.send_event(event);
        });

        let (tx, rx) = mpsc::unbounded_channel();
        self.files = Some(tx);
        self.rt.spawn(send_dropped(
            self.conn.clone(),
            self.session.host.name.clone(),
            self.features,
            rx,
            self.proxy.clone(),
        ));
        let context = performance::SessionContext {
            profile: Some(format!("{:?}", self.session.profile).to_ascii_lowercase()),
            route: Some(self.via.to_owned()),
            encoder: Some(self.session.encoder.clone()),
            decoder: Some(self.decoder().to_owned()),
            resolution: Some(format!("{}x{}", self.session.width, self.session.height)),
            viewer_os: Some(std::env::consts::OS.to_owned()),
        };
        self.rt.spawn(report(
            self.conn.clone(),
            telemetry,
            context,
            self.video_size.clone(),
            self.proxy.clone(),
        ));

        let volume = audio.as_ref().and_then(|a| a.get("vol").ok());
        self.media = Some(ClientMedia {
            _video: video,
            _audio: audio,
            volume,
            overlay,
            #[cfg(target_os = "linux")]
            stats_border: None,
            #[cfg(target_os = "linux")]
            stats_border_parts,
        });
        // A command-line opt-in applies only to the first connection.
        if std::mem::take(&mut self.opts.mic) {
            self.share_mic(true);
        } else if !self.opts.view_only {
            self.mic_status(Microphone::Off);
        }
        Ok(())
    }

    fn playback_failed(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        let had_output = self
            .playback_progress
            .as_ref()
            .is_some_and(|p| p.lock().unwrap().has_output());
        match advance_playback_route(&mut self.routes, had_output) {
            PlaybackRecovery::Fallback { failed } => {
                log::warn!(
                    "playback ({} -> {}) failed: {error:#}. Trying {} -> {}",
                    failed.decoder,
                    failed.sink,
                    self.decoder(),
                    self.sink(),
                );
                self.viewer.max_fps = media::viewer_fps(
                    self.decoder(),
                    self.opts.profile.client_request(),
                    self.opts.fps,
                );
                self.conn.close(0u32.into(), b"retrying video playback");
                self.begin_reconnect("video playback failed");
            }
            PlaybackRecovery::RetryCurrent => {
                log::warn!(
                    "playback ({} -> {}) interrupted: {error:#}. Retrying",
                    self.decoder(),
                    self.sink(),
                );
                self.conn.close(0u32.into(), b"retrying video playback");
                self.begin_reconnect("video playback interrupted");
            }
            PlaybackRecovery::GiveUp => {
                self.fail(
                    event_loop,
                    error.context(format!(
                        "playback ({} -> {}) failed",
                        self.decoder(),
                        self.sink()
                    )),
                );
            }
        }
    }

    fn begin_reconnect(&mut self, reason: &str) {
        self.share_mic(false);
        self.reconnecting = true;
        self.gamepad = None;
        self.input = None;
        self.files = None;
        self.sending = 0;
        self.sent_shortcut_mods.clear();
        self.scroll = (0.0, 0.0);
        self.motion = (0.0, 0.0);
        self.pointer = RemotePointer::default();
        self.capture.forget_host_pointer();
        self.return_to = None;
        self.set_captured(false);
        self.playback_progress = None;
        self.start_media_teardown();
        log::info!("{reason}, reconnecting…");
        crate::events::emit(&crate::events::ChildEvent::SessionReconnecting);

        let opts = self.opts.clone();
        let viewer = self.viewer;
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let result = reconnect(opts, viewer).await;
            let _ = proxy.send_event(UserEvent::Reconnected(Box::new(result)));
        });
    }

    fn resume_connection(&mut self, event_loop: &ActiveEventLoop, connected: Connected) {
        let (
            conn,
            session,
            control,
            via,
            (features, input_features, media_features, gamepad_features),
        ) = connected;
        self.conn = conn;
        self.session = session;
        self.via = via;
        self.features = features;
        self.input_features = input_features;
        self.media_features = media_features;
        self.gamepad_features = gamepad_features;
        self.reconnecting = false;
        announce(&self.session, via, self.route());
        // Ensure the previous video sink has released the window handle before
        // the new sink binds to it.
        self.finish_media_teardown();
        let Some(window) = self.window.clone() else {
            return self.fail(event_loop, anyhow!("the viewer window closed"));
        };
        if let Err(e) = self.start(&window) {
            return self.playback_failed(event_loop, e);
        }
        if self.muted {
            self.set_muted(true);
        }
        if self.capture.should_retry_grab(self.reconnecting) {
            self.set_captured(true);
        }
        self.fullscreen_bar.raise();
        self.stats_hud.raise();
        window.set_title(&self.title());
        attach_clipboard(
            &self.rt,
            control,
            self.clipboard_focus.subscribe(),
            self.opts.view_only,
        );
    }

    fn is_mouse_captured(&self) -> bool {
        self.capture.is_active() || self.capture.wants_capture()
    }

    fn set_captured(&mut self, on: bool) -> bool {
        if on && !self.capture.can_grab(self.reconnecting) {
            self.fullscreen_bar.set_captured(self.is_mouse_captured());
            return false;
        }
        let Some(window) = self.window.clone() else {
            self.capture.set_active(false);
            self.fullscreen_bar.set_captured(self.is_mouse_captured());
            return false;
        };
        self.motion = (0.0, 0.0);
        if on {
            center_cursor(&window);
            // Hide the local cursor before grabbing so XWayland sees the hidden
            // pointer at grab time and activates pointer lock immediately.
            window.set_cursor_visible(false);
            let grabbed = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
            if let Err(e) = grabbed {
                self.capture.set_active(false);
                self.fullscreen_bar.set_captured(self.is_mouse_captured());
                self.show_pointer();
                log::debug!("could not capture the mouse yet: {e}");
                return false;
            }
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
        }
        self.capture.set_active(on);
        self.pace.set_pointer_steady(on);
        self.fullscreen_bar.set_captured(self.is_mouse_captured());
        self.show_pointer();
        // With our own cursor hidden, the host draws its pointer into the video.
        if self.pointer.forwarded {
            self.send(Input::DrawPointer { on });
        }
        window.set_title(&self.title());
        true
    }

    fn toggle_fullscreen(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let on = window.fullscreen().is_none();
        self.fullscreen = on;
        // Release the OS cursor grab before changing window geometry/Space so
        // Windows ClipCursor and macOS fullscreen transitions don't stick.
        let was_captured = self.capture.is_active();
        if was_captured {
            self.set_captured(false);
        }
        window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        if (was_captured || self.capture.wants_capture())
            && self.capture.should_retry_grab(self.reconnecting)
        {
            self.set_captured(true);
        }
        self.fullscreen_bar.set_layout(&window);
        self.fullscreen_bar.set_captured(self.is_mouse_captured());
        self.fullscreen_bar.set_fullscreen(on, Instant::now());
        self.show_pointer();
        self.update_system_keys();
    }

    /// Takes Alt+Tab and the other system shortcuts from the local desktop,
    /// or gives them back, to match the focus, fullscreen state and setting.
    /// A grab that fails is retried on the next focus or resize.
    fn update_system_keys(&mut self) {
        if let Some(window) = self.window.clone() {
            let want = self.system_keys.wants(self.focused, self.fullscreen);
            if want != self.key_grab.is_active() && self.key_grab.set(&window, want) == want {
                log::debug!(
                    "system shortcuts {}",
                    if want { "go to the host" } else { "stay here" }
                );
            }
        }
        let shown = (!self.opts.view_only).then(|| self.key_grab.is_active());
        self.fullscreen_bar.set_system_keys(shown);
    }

    /// Switches whether Alt+Tab goes to the host, from `Ctrl+Alt+K` or the
    /// fullscreen bar's "Send Alt+Tab" button.
    fn toggle_system_keys(&mut self) {
        let Some(on) = self.system_keys.toggle(self.fullscreen) else {
            return;
        };
        self.update_system_keys();
        let taken = self.key_grab.is_active();
        if on && !taken {
            log::warn!(
                "Alt+Tab stays on this computer: it could not take the keyboard from the desktop"
            );
        } else {
            log::info!(
                "Alt+Tab and the Windows key {} (Ctrl+Alt+K switches)",
                if taken {
                    "go to the other computer"
                } else {
                    "stay on this computer"
                }
            );
        }
    }

    /// Sends a system shortcut key the local desktop would otherwise act on.
    fn system_key(&mut self, code: KeyCode, down: bool) {
        if self.opts.view_only || !self.sent_shortcut_mods.observe(code, down) {
            return;
        }
        self.send(Input::Key { code, down });
    }

    /// Takes a pointer shape from the host and shows it.
    fn pointer_changed(&mut self, event_loop: &ActiveEventLoop, msg: proto::Cursor) {
        let id = match msg {
            proto::Cursor::Shape {
                id,
                width,
                height,
                hot_x,
                hot_y,
                rgba,
            } => {
                let cursor = if rgba.iter().skip(3).step_by(4).all(|&a| a == 0) {
                    None
                } else {
                    match CustomCursor::from_rgba(rgba, width, height, hot_x, hot_y) {
                        Ok(source) => Some(event_loop.create_custom_cursor(source)),
                        Err(e) => {
                            log::debug!("unusable pointer shape from the host: {e}");
                            return;
                        }
                    }
                };
                self.pointer.shapes.insert(id, cursor);
                id
            }
            proto::Cursor::Show { id } => id,
        };
        if !self.pointer.shapes.contains_key(&id) {
            return;
        }
        if !self.pointer.forwarded {
            self.pointer.forwarded = true;
            if self.capture.is_active() {
                self.send(Input::DrawPointer { on: true });
            }
        }
        self.pointer.current = Some(id);
        let hidden = matches!(self.pointer.shapes.get(&id), Some(None));
        if self.capture.host_pointer(hidden) {
            self.follow_host_pointer(hidden);
        }
        self.show_pointer();
    }

    /// Captures the mouse when the host hides its pointer and releases it when
    /// the pointer shows again, putting the local pointer back where it was.
    /// A pointer outside the window is captured once it comes back in.
    fn follow_host_pointer(&mut self, hidden: bool) {
        if hidden {
            if let Some(at) = self.cursor_at
                && !self.capture.is_active()
                && self.set_captured(true)
            {
                self.return_to = Some(at);
            }
        } else {
            let was_active = self.capture.is_active();
            self.set_captured(false);
            if was_active && let (Some(at), Some(window)) = (self.return_to.take(), &self.window) {
                let _ = window.set_cursor_position(at);
                self.cursor_at = Some(at);
            }
        }
        self.fullscreen_bar.set_captured(self.is_mouse_captured());
    }

    /// Shows the host's pointer as this window's cursor, or no cursor while
    /// the mouse is captured or the host hides its pointer. Before any shape
    /// arrives the cursor is the ordinary one.
    fn show_pointer(&self) {
        let Some(window) = &self.window else { return };
        if self.capture.is_active() {
            window.set_cursor_visible(false);
            return;
        }
        if self.fullscreen_bar.is_hovered() {
            window.set_cursor(CursorIcon::Pointer);
            window.set_cursor_visible(true);
            return;
        }
        match self
            .pointer
            .current
            .and_then(|id| self.pointer.shapes.get(&id))
        {
            Some(Some(cursor)) => {
                window.set_cursor(cursor.clone());
                window.set_cursor_visible(true);
            }
            Some(None) => window.set_cursor_visible(false),
            None => {
                window.set_cursor(CursorIcon::Default);
                window.set_cursor_visible(true);
            }
        }
    }

    fn set_picture(&mut self, picture: media::Picture) {
        self.picture = picture;
        if let Some(media) = &self.media {
            media::apply_picture(&media._video, picture);
        }
    }

    fn mic_status(&mut self, status: Microphone) {
        match &status {
            Microphone::Failed(why) => log::warn!("microphone unavailable: {why}"),
            Microphone::Live => log::info!("sharing microphone with {}", self.session.host.name),
            Microphone::Off if self.microphone != Microphone::Off => log::info!("microphone off"),
            _ => {}
        }
        crate::events::emit(&crate::events::ChildEvent::SessionMicrophone(
            status.clone(),
        ));
        self.stats_hud.set_mic_live(status == Microphone::Live);
        self.microphone = status;
        if let Some(window) = &self.window {
            window.set_title(&self.title());
        }
    }

    fn share_mic(&mut self, on: bool) {
        if !on {
            if let Some(task) = self.mic_task.take() {
                task.abort();
                self.mic_status(Microphone::Off);
            }
            return;
        }
        if self.opts.view_only
            || self.reconnecting
            || self.media.is_none()
            || self.mic_task.is_some()
        {
            return;
        }
        self.mic_status(Microphone::Starting);
        let proxy = self.proxy.clone();
        let conn = self.conn.clone();
        self.mic_task = Some(self.rt.spawn(async move {
            let id = tokio::task::id();
            let live = || {
                let _ = proxy.send_event(UserEvent::MicStatus(id, Microphone::Live));
            };
            if let Err(e) = crate::microphone::share(conn, live).await {
                let _ = proxy.send_event(UserEvent::MicStatus(
                    id,
                    Microphone::Failed(format!("{e:#}")),
                ));
            }
        }));
    }

    fn set_muted(&mut self, on: bool) {
        let Some(volume) = self.media.as_ref().and_then(|m| m.volume.as_ref()) else {
            return;
        };
        volume.set_property("mute", on);
        self.muted = on;
        // The launcher reads these lines to show the session's state.
        log::info!("{}", if on { "audio muted" } else { "audio unmuted" });
        crate::events::emit(&crate::events::ChildEvent::SessionMuted(on));
        if let Some(w) = &self.window {
            w.set_title(&self.title());
        }
    }

    fn title(&self) -> String {
        let s = &self.session;
        let hint = if self.capture.is_active() {
            " — mouse captured, Ctrl+Alt+G releases"
        } else if s.profile == Profile::Game && !self.opts.view_only {
            " — mouse uncaptured, Ctrl+Alt+G captures"
        } else {
            ""
        };
        if self.reconnecting {
            return format!("{} — reconnecting…", s.host.name);
        }
        // Nothing else in the window shows that keyboard and mouse are ignored.
        let view_only = if self.opts.view_only {
            " — view only"
        } else {
            ""
        };
        let muted = if self.muted { " — sound muted" } else { "" };
        let mic = match self.microphone {
            Microphone::Off => "",
            Microphone::Starting => " — starting mic…",
            Microphone::Live => " — MIC ON",
            Microphone::Failed(_) => " — mic unavailable",
        };
        let files = match self.sending {
            0 => String::new(),
            1 => " — sending 1 file".into(),
            n => format!(" — sending {n} files"),
        };
        let decode = software_playback_note(self.decoder(), self.sink());
        format!(
            "{} ({}) — {}{view_only}{mic}{muted}{hint}{decode}{files}",
            s.host.name, s.host.os, s.profile
        )
    }

    /// Window position to a fraction of the host screen, or `None` when the
    /// pointer is in the black bars that keep the picture's shape.
    fn to_host(&self, pos: PhysicalPosition<f64>) -> Option<(f32, f32)> {
        let size = self.window.as_ref()?.inner_size();
        let (w, h) = unpack_size(self.video_size.load(Ordering::Relaxed));
        let (vw, vh) = if w > 0 && h > 0 {
            (w, h)
        } else {
            (self.session.width, self.session.height)
        };
        video_fraction(pos, size, vw, vh)
    }

    fn toggle_stats(&mut self) {
        let on = self.stats_hud.toggle();
        log::info!("stats HUD {}", if on { "on" } else { "off" });
        #[cfg(target_os = "linux")]
        if let Some(media) = &mut self.media {
            if on {
                media.ensure_stats_border(self.proxy.clone(), self.conn.stable_id());
                if let Some(window) = &self.window {
                    media.update_stats_border(window.inner_size(), None);
                }
            } else {
                media.hide_stats_border();
            }
        }
    }

    fn toggle_capture(&mut self) {
        if let Some(on) = self.capture.toggle() {
            self.return_to = None;
            self.set_captured(on);
        }
    }

    /// Handles Ctrl+Alt shortcuts. Returns true if the key was ours.
    fn shortcut(&mut self, event_loop: &ActiveEventLoop, code: KeyCode) -> bool {
        if !(self.modifiers.control_key() && self.modifiers.alt_key()) {
            return false;
        }
        let release_mods = |app: &mut Self| {
            for key in app.sent_shortcut_mods.take_held() {
                app.send(Input::Key {
                    code: key,
                    down: false,
                });
            }
        };
        match code {
            KeyCode::KeyG => {
                release_mods(self);
                self.toggle_capture();
            }
            KeyCode::KeyF => {
                release_mods(self);
                self.toggle_fullscreen();
            }
            KeyCode::KeyI if !self.opts.view_only => {
                release_mods(self);
                self.share_mic(self.mic_task.is_none());
            }
            KeyCode::KeyM => {
                release_mods(self);
                self.set_muted(!self.muted);
            }
            KeyCode::KeyK if !self.opts.view_only => {
                release_mods(self);
                self.toggle_system_keys();
            }
            KeyCode::KeyS => {
                release_mods(self);
                self.toggle_stats();
            }
            KeyCode::KeyQ => {
                self.sent_shortcut_mods.clear();
                self.set_captured(false);
                self.send(Input::ReleaseAll);
                self.conn.close(0u32.into(), b"bye");
                event_loop.exit();
            }
            _ => return false,
        }
        true
    }
}

/// Returns the takeover reason when the host closed `conn` with
/// `proto::TAKEN_OVER`, or `None` for any other close reason.
fn is_host_restart_reason(code: u32, reason: &[u8]) -> bool {
    code == 0 && reason == b"host stopped"
}

fn host_is_restarting(conn: &quinn::Connection) -> bool {
    match conn.close_reason() {
        Some(quinn::ConnectionError::ApplicationClosed(close)) => is_host_restart_reason(
            u32::try_from(u64::from(close.error_code)).unwrap_or(u32::MAX),
            close.reason.as_ref(),
        ),
        _ => false,
    }
}

fn taken_over_reason(conn: &quinn::Connection) -> Option<String> {
    match conn.close_reason() {
        Some(quinn::ConnectionError::ApplicationClosed(close))
            if close.error_code == proto::TAKEN_OVER.into() =>
        {
            let why = String::from_utf8_lossy(&close.reason).into_owned();
            Some(if why.is_empty() {
                "another viewer took over this desktop".into()
            } else {
                why
            })
        }
        _ => None,
    }
}

pub(crate) const MIN_WINDOW_SIZE: LogicalSize<u32> = LogicalSize::new(640, 360);

fn initial_window_size(
    video: PhysicalSize<u32>,
    monitor: PhysicalSize<u32>,
    min: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    let max_width = (monitor.width as f64 * 0.9).max(1.0);
    let max_height = (monitor.height as f64 * 0.85).max(1.0);
    // The sink centers the video, so the right stats border needs an equal
    // amount of space on the left. Keep most of the width on small displays.
    let side_bars = if cfg!(target_os = "linux") {
        192.0_f64.min(max_width / 4.0)
    } else {
        0.0
    };
    let video_w = video.width.max(1) as f64;
    let video_h = video.height.max(1) as f64;
    let max_fit = ((max_width - side_bars) / video_w).min(max_height / video_h);
    let min_w = (min.width as f64).min(max_width);
    let min_h = (min.height as f64).min(max_height);
    let min_fit = ((min_w - side_bars).max(0.0) / video_w).max(min_h / video_h);
    let fit = 1.0_f64.max(min_fit).min(max_fit);
    PhysicalSize::new(
        ((video_w * fit + side_bars).round() as u32)
            .max(min_w.round() as u32)
            .min(max_width.round() as u32)
            .max(1),
        ((video_h * fit).round() as u32)
            .max(min_h.round() as u32)
            .min(max_height.round() as u32)
            .max(1),
    )
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (w, h) = (self.session.width, self.session.height);
        let mut min_logical = MIN_WINDOW_SIZE;
        let mut size =
            PhysicalSize::new(w.max(MIN_WINDOW_SIZE.width), h.max(MIN_WINDOW_SIZE.height));
        if let Some(monitor) = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next())
        {
            let m = monitor.size();
            let scale = monitor.scale_factor();
            let min_physical = MIN_WINDOW_SIZE.to_physical::<u32>(scale);
            size = initial_window_size(PhysicalSize::new(w, h), m, min_physical);
            let m_logical = m.to_logical::<u32>(scale);
            min_logical = LogicalSize::new(
                MIN_WINDOW_SIZE.width.min(m_logical.width.max(1)),
                MIN_WINDOW_SIZE.height.min(m_logical.height.max(1)),
            );
        }
        let mut attrs = Window::default_attributes()
            .with_title(self.title())
            .with_inner_size(size)
            .with_min_inner_size(min_logical);
        #[cfg(target_os = "macos")]
        if self.session.profile == Profile::Game {
            use winit::platform::macos::WindowAttributesExtMacOS;
            // Suppress macOS menu bar and Dock hover popups during fullscreen gameplay.
            attrs = attrs.with_borderless_game(true);
        }
        if self.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => return self.fail(event_loop, e.into()),
        };
        let focused = window.has_focus();
        #[cfg(target_os = "linux")]
        let focused = focused || x11_window_focused(&window).unwrap_or(false);
        self.clipboard_focus.send_replace(focused);
        let grab_now = self.capture.set_focused(focused);
        self.window = Some(window.clone());
        if let Err(e) = self.start(&window) {
            self.playback_failed(event_loop, e);
            return;
        }
        if grab_now == Some(true) {
            self.set_captured(true);
        }
        self.fullscreen_bar.attach(&window);
        self.fullscreen_bar.set_focused(focused);
        self.fullscreen_bar.set_captured(self.is_mouse_captured());
        self.fullscreen_bar
            .set_fullscreen(self.fullscreen, Instant::now());
        self.stats_hud.attach(&window);
        self.focused = focused;
        self.update_system_keys();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Ended(reason) => {
                log::info!("session ended: {reason}");
                crate::events::emit(&crate::events::ChildEvent::SessionEnded { reason });
                self.set_captured(false);
                self.send(Input::ReleaseAll);
                self.conn.close(0u32.into(), b"bye");
                event_loop.exit();
            }
            UserEvent::StreamEnded(id, reason)
                if id == self.conn.stable_id() && !self.reconnecting =>
            {
                if let Some(why) = taken_over_reason(&self.conn) {
                    // Another viewer took the desktop: don't take it back.
                    self.user_event(event_loop, UserEvent::Ended(why));
                } else if host_is_restarting(&self.conn) {
                    self.begin_reconnect("host is restarting");
                } else if matches!(
                    self.conn.close_reason(),
                    Some(quinn::ConnectionError::TimedOut)
                ) {
                    self.begin_reconnect("connection timed out");
                } else {
                    self.user_event(event_loop, UserEvent::Ended(reason));
                }
            }
            UserEvent::PlaybackFailed(id, reason)
                if id == self.conn.stable_id() && !self.reconnecting =>
            {
                if let Some(why) = taken_over_reason(&self.conn) {
                    // Teardown errors after a takeover must not reconnect and steal it back.
                    self.user_event(event_loop, UserEvent::Ended(why));
                } else {
                    self.playback_failed(event_loop, anyhow!(reason));
                }
            }
            UserEvent::Reconnected(result) => match *result {
                Ok(connected) => self.resume_connection(event_loop, connected),
                Err(e) => self.fail(event_loop, e),
            },
            UserEvent::ToggleStats => self.toggle_stats(),
            UserEvent::ToggleCapture => self.toggle_capture(),
            UserEvent::ToggleFullscreen => self.toggle_fullscreen(),
            UserEvent::ToggleSystemKeys => {
                if !self.opts.view_only {
                    self.toggle_system_keys();
                }
            }
            UserEvent::Mute(on) => self.set_muted(on.unwrap_or(!self.muted)),
            UserEvent::ShareMic(on) => self.share_mic(on),
            UserEvent::MicStatus(id, status) => {
                // Ignore delayed startup/errors after stopping or switching sessions.
                if self.mic_task.as_ref().is_some_and(|task| task.id() == id) {
                    if matches!(status, Microphone::Failed(_)) {
                        self.mic_task = None;
                    }
                    self.mic_status(status);
                }
            }
            UserEvent::Picture(picture) => self.set_picture(picture),
            UserEvent::SystemKey { code, down } => self.system_key(code, down),
            UserEvent::Show(source) => {
                if let Some(window) = &self.window {
                    show_window(window, source);
                }
            }
            UserEvent::Pointer(id, msg) if id == self.conn.stable_id() && !self.reconnecting => {
                self.pointer_changed(event_loop, msg);
            }
            UserEvent::FileDone(id) if id == self.conn.stable_id() && !self.reconnecting => {
                self.sending = self.sending.saturating_sub(1);
                if let Some(w) = &self.window {
                    w.set_title(&self.title());
                }
            }
            UserEvent::StatsSample(id, sample) => {
                if id == self.conn.stable_id() && !self.reconnecting {
                    if let Some(hud_sample) = sample.clone() {
                        self.stats_hud.update_sample(hud_sample);
                    }
                    #[cfg(target_os = "linux")]
                    if self.stats_hud.enabled()
                        && let (Some(window), Some(media)) = (&self.window, &mut self.media)
                    {
                        media.ensure_stats_border(self.proxy.clone(), id);
                        media.update_stats_border(window.inner_size(), sample);
                    }
                }
            }
            UserEvent::StreamEnded(..)
            | UserEvent::PlaybackFailed(..)
            | UserEvent::Pointer(..)
            | UserEvent::FileDone(_) => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.set_captured(false);
                self.send(Input::ReleaseAll);
                self.conn.close(0u32.into(), b"bye");
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                #[cfg(not(target_os = "linux"))]
                let _ = size;
                if let Some(m) = &mut self.media {
                    #[cfg(target_os = "linux")]
                    if self.stats_hud.enabled() {
                        m.update_stats_border(size, None);
                    }
                    m.overlay.expose();
                }
                if let Some(window) = self.window.clone() {
                    ensure_windows_keyboard_focus(&window);
                    let fs = window.fullscreen().is_some();
                    if fs != self.fullscreen {
                        self.fullscreen = fs;
                        self.fullscreen_bar.set_fullscreen(fs, Instant::now());
                    }
                    self.fullscreen_bar.set_layout(&window);
                    self.stats_hud.set_layout(&window);
                }
                if self.capture.should_retry_grab(self.reconnecting) {
                    self.set_captured(true);
                }
                self.update_system_keys();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(m) = &mut self.media {
                    m.overlay.expose();
                }
                if let Some(window) = self.window.clone() {
                    ensure_windows_keyboard_focus(&window);
                    let fs = window.fullscreen().is_some();
                    if fs != self.fullscreen {
                        self.fullscreen = fs;
                        self.fullscreen_bar.set_fullscreen(fs, Instant::now());
                    }
                    self.fullscreen_bar.set_layout(&window);
                    self.stats_hud.set_layout(&window);
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(m) = &mut self.media {
                    m.overlay.expose();
                }
                self.fullscreen_bar.raise();
                self.stats_hud.raise();
            }
            WindowEvent::Focused(focused) => {
                if focused && let Some(window) = self.window.as_ref() {
                    ensure_windows_keyboard_focus(window);
                }
                self.clipboard_focus.send_replace(focused);
                self.focused = focused;
                self.update_system_keys();
                let grab_change = self.capture.set_focused(focused);
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.sent_shortcut_mods.clear();
                    self.send(Input::ReleaseAll);
                }
                let bar_hover_changed = self.fullscreen_bar.set_focused(focused)
                    | self.fullscreen_bar.set_captured(self.is_mouse_captured());
                if let Some(on) = grab_change {
                    self.set_captured(on);
                } else if bar_hover_changed {
                    self.show_pointer();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::DroppedFile(path) => {
                if let Some(tx) = &self.files
                    && tx.send(path).is_ok()
                {
                    self.sending += 1;
                    if let Some(w) = &self.window {
                        w.set_title(&self.title());
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(msg) = text_fallback_input(
                    self.input_features,
                    ModifiersState::empty(),
                    Some(text.as_str()),
                ) {
                    self.send(msg);
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let down = event.state == ElementState::Pressed;
                if event.repeat {
                    // The host's own key repeat takes care of held keys.
                    return;
                }
                let PhysicalKey::Code(code) = event.physical_key else {
                    if down
                        && let Some(msg) = text_fallback_input(
                            self.input_features,
                            self.modifiers,
                            event.text.as_deref(),
                        )
                    {
                        self.send(msg);
                    }
                    return;
                };
                if down && self.shortcut(event_loop, code) {
                    return;
                }
                if !self.sent_shortcut_mods.observe(code, down) {
                    return;
                }
                self.send(Input::Key { code, down });
            }
            WindowEvent::CursorMoved { position, .. } => {
                if !self.capture.is_active() {
                    self.cursor_at = Some(position);
                }
                if self.capture.should_retry_grab(self.reconnecting) {
                    self.set_captured(true);
                }
                let bar = self
                    .fullscreen_bar
                    .on_cursor_moved(position, Instant::now());
                if bar.hover_changed {
                    self.show_pointer();
                }
                if !bar.consume && self.capture.allow_absolute() {
                    if let Some((x, y)) = self.to_host(position) {
                        self.pointer_on_picture = true;
                        self.send(Input::MouseAbs { x, y });
                    } else {
                        self.pointer_on_picture = false;
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if !self.capture.is_active() {
                    self.cursor_at = None;
                }
                if self.fullscreen_bar.on_cursor_left() {
                    self.show_pointer();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let bar = self
                    .fullscreen_bar
                    .on_mouse_input(button, state, Instant::now());
                if bar.exit_fullscreen {
                    self.toggle_fullscreen();
                }
                if bar.toggle_system_keys {
                    self.toggle_system_keys();
                }
                if bar.consume {
                    return;
                }
                let down = state == ElementState::Pressed;
                if down && let Some(window) = self.window.as_ref() {
                    ensure_windows_keyboard_focus(window);
                }
                if down && self.capture.should_retry_grab(self.reconnecting) {
                    self.set_captured(true);
                }
                // A press in the black bars is not a click on the remote
                // desktop. Releases still go through so a drag that ends in
                // the bar does not leave the button held.
                if down && self.capture.allow_absolute() && !self.pointer_on_picture {
                    return;
                }
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Back,
                    winit::event::MouseButton::Forward => MouseButton::Forward,
                    winit::event::MouseButton::Other(_) => return,
                };
                self.send(Input::Button { button, down });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // winit: positive y scrolls up. Ours: positive dy scrolls down.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64, -y as f64),
                    MouseScrollDelta::PixelDelta(p) => (p.x / 40.0, -p.y / 40.0),
                };
                self.scroll.0 += dx;
                self.scroll.1 += dy;
                let (sx, sy) = (self.scroll.0.trunc(), self.scroll.1.trunc());
                self.scroll.0 -= sx;
                self.scroll.1 -= sy;
                if sx != 0.0 || sy != 0.0 {
                    self.send(Input::Scroll {
                        dx: sx as i32,
                        dy: sy as i32,
                    });
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event {
            if !self.capture.allow_relative() {
                return;
            }
            if let Some((dx, dy)) = accumulate_relative_motion(&mut self.motion, delta) {
                self.send(Input::MouseRel { dx, dy });
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.fullscreen_bar.poll_timeout(Instant::now());
        match self.fullscreen_bar.next_deadline() {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.share_mic(false);
        self.set_captured(false);
        // Hand the keyboard back while winit's display is still open.
        self.key_grab.release();
        self.clipboard_focus.send_replace(false);
        self.gamepad = None;
        self.fullscreen_bar.detach();
        self.stats_hud.detach();
        // Stop playback before the window it draws into goes away.
        self.media = None;
        self.finish_media_teardown();
        self.window = None;
    }
}

fn show_window(window: &Window, _source: Option<u32>) {
    #[cfg(target_os = "linux")]
    if let Some(source) = _source {
        match activate_x11_window(window, source) {
            Ok(()) => return,
            Err(e) => log::debug!("could not request session activation: {e:#}"),
        }
    }
    #[cfg(windows)]
    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(handle) = handle.as_raw()
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };
        let hwnd = handle.hwnd.get() as _;
        // SAFETY: the handle belongs to this live window on the event-loop thread.
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
        ensure_windows_keyboard_focus(window);
        return;
    }
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
        #[allow(deprecated)]
        let _ = NSRunningApplication::currentApplication().activateWithOptions(
            NSApplicationActivationOptions::ActivateAllWindows
                | NSApplicationActivationOptions::ActivateIgnoringOtherApps,
        );
    }
    window.set_minimized(false);
    window.focus_window();
}

/// Converts IME commits or unmapped physical key presses into `Input::Text`
/// when the host accepts text injection and no shortcut modifier is held.
fn text_fallback_input(
    features: InputFeatures,
    modifiers: ModifiersState,
    text: Option<&str>,
) -> Option<Input> {
    if !features.text || modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    let text = text?;
    if text.is_empty() || text.chars().all(char::is_control) {
        return None;
    }
    Some(Input::Text {
        text: text.to_owned(),
    })
}

/// Keeps Win32 keyboard focus on winit's top-level window when GStreamer's
/// `d3d11videosink`/`d3dvideosink`/`glimagesink` creates an internal `WS_CHILD`
/// swapchain window inside it. Disabling child windows makes Win32 route all
/// mouse and keyboard input straight to the parent winit HWND without
/// affecting DXGI/OpenGL presentation or resizing.
#[cfg(windows)]
fn ensure_windows_keyboard_focus(window: &Window) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        EnableWindow, GetFocus, IsWindowEnabled, SetFocus,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetForegroundWindow};
    use windows_sys::core::BOOL;

    unsafe extern "system" fn disable_child(child: HWND, _lparam: LPARAM) -> BOOL {
        // SAFETY: `child` is a live child HWND enumerated by Win32.
        unsafe {
            if IsWindowEnabled(child) != 0 {
                EnableWindow(child, 0);
            }
        }
        1
    }

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: `hwnd` belongs to this live winit window on the UI thread.
    unsafe {
        EnumChildWindows(hwnd, Some(disable_child), 0);
        if GetForegroundWindow() == hwnd && GetFocus() != hwnd {
            SetFocus(hwnd);
        }
    }
}

#[cfg(not(windows))]
fn ensure_windows_keyboard_focus(_window: &Window) {}

#[cfg(target_os = "linux")]
fn x11_window_id(window: &Window) -> Result<u32> {
    match window.window_handle()?.as_raw() {
        RawWindowHandle::Xlib(h) => Ok(h.window.try_into()?),
        RawWindowHandle::Xcb(h) => Ok(h.window.get()),
        _ => bail!("session is not an X11 window"),
    }
}

#[cfg(target_os = "linux")]
fn x11_window_focused(window: &Window) -> Result<bool> {
    use x11rb::protocol::xproto::ConnectionExt as _;

    // Winit's X11 has_focus() reflects the last focus event it processed.
    let (conn, _) = x11rb::connect(None)?;
    Ok(conn.get_input_focus()?.reply()?.focus == x11_window_id(window)?)
}

#[cfg(target_os = "linux")]
fn activate_x11_window(window: &Window, source: u32) -> Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask};

    let target = x11_window_id(window)?;
    let (conn, _) = x11rb::connect(None)?;
    let root = conn.query_tree(target)?.reply()?.root;
    let active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    let user_time = conn.intern_atom(false, b"_NET_WM_USER_TIME")?.reply()?.atom;
    let time_window = conn
        .intern_atom(false, b"_NET_WM_USER_TIME_WINDOW")?
        .reply()?
        .atom;
    let time_window = conn
        .get_property(false, source, time_window, AtomEnum::WINDOW, 0, 1)?
        .reply()?
        .value32()
        .and_then(|mut value| value.next())
        .unwrap_or(source);
    let timestamp = conn
        .get_property(false, time_window, user_time, AtomEnum::CARDINAL, 0, 1)?
        .reply()?
        .value32()
        .and_then(|mut value| value.next())
        .unwrap_or(x11rb::CURRENT_TIME);
    // Request activation on behalf of the window that received the click.
    // On X11 the window manager also restores an iconified window on activation.
    let message = ClientMessageEvent::new(32, target, active, [1, timestamp, source, 0, 0]);
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        message,
    )?
    .check()?;
    conn.flush()?;
    Ok(())
}

fn appsrc(pipe: &Pipe) -> Result<AppSrc> {
    pipe.get("src")?
        .downcast::<AppSrc>()
        .map_err(|_| anyhow!("src is not an appsrc"))
}

fn start_audio(profile: Profile, playout: &Playout) -> Result<(Pipe, AppSrc)> {
    let mut pipe = Pipe::parse(&media::client_audio())?;
    media::configure_client_audio(&pipe, profile)?;
    playout.attach(&pipe);
    let src = appsrc(&pipe)?;
    attach_audio_gap_bridge(&src)?;
    pipe.start("audio", |e| log::warn!("audio playback stopped: {e}"))?;
    Ok((pipe, src))
}

/// Converts empty `GAP`-flagged buffers pushed into the audio `appsrc` into
/// downstream `GST_EVENT_GAP` events on `appsrc`'s streaming thread so
/// `opusdec plc=true` runs packet loss concealment in exact packet order.
fn attach_audio_gap_bridge(src: &AppSrc) -> Result<()> {
    let pad = src
        .static_pad("src")
        .context("audio appsrc has no src pad")?;
    pad.add_probe(gst::PadProbeType::BUFFER, |pad, info| {
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        if !buffer.flags().contains(gst::BufferFlags::GAP) || buffer.size() != 0 {
            return gst::PadProbeReturn::Ok;
        }
        if let Some(pts) = buffer.pts() {
            let mut gap = gst::event::Gap::builder(pts);
            if let Some(dur) = buffer.duration() {
                gap = gap.duration(dur);
            }
            pad.push_event(gap.build());
        }
        gst::PadProbeReturn::Drop
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn receive_video(
    conn: quinn::Connection,
    src: AppSrc,
    playout: Arc<Playout>,
    telemetry: Arc<ViewerTelemetry>,
    timings: bool,
    pointer: Option<EventLoopProxy<UserEvent>>,
    rumble: Option<mpsc::UnboundedSender<GamepadRumble>>,
    progress: Option<PlaybackWatch>,
    profile: Profile,
) -> Result<()> {
    let (mut frames, shapes, rumble_stream) = framelink::accept(
        conn.clone(),
        timings,
        profile.reorder_policy(),
        Some(telemetry.clone()),
    );
    if let Some(proxy) = pointer {
        tokio::spawn(receive_pointer(conn.clone(), shapes, proxy));
    }
    if let Some(tx) = rumble {
        tokio::spawn(receive_gamepad_rumble(rumble_stream, tx));
    }
    // Decides which frames reach the decoder, and reports queueing delay to
    // the host's pacer every 50 ms.
    let started = Instant::now();
    let receiver = Arc::new(Mutex::new(pacer::Receiver::new(profile)));
    let reporter = tokio::spawn({
        let conn = conn.clone();
        let receiver = receiver.clone();
        async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tick.tick().await;
                let feedback = receiver.lock().unwrap().feedback(started.elapsed());
                if let Some(feedback) = feedback {
                    framelink::send_feedback(&conn, feedback);
                }
            }
        }
    });
    let _reporter = AbortOnDrop(reporter);
    while let Some((id, frame, reorder_wait)) = frames.next().await? {
        let backlog = queued_frames(&src);
        let now = started.elapsed();
        // Exclude local reorder-buffer hold time so a missing frame waiting out
        // `grace` isn't reported to the host as network queueing delay.
        let arrived = now.saturating_sub(reorder_wait);
        let (arrival, urgent) = {
            let mut r = receiver.lock().unwrap();
            let arrival = r.arrive(
                arrived,
                id,
                frame.keyframe,
                Duration::from_micros(frame.timestamp_us),
                backlog,
            );
            let urgent = r.take_urgent_feedback(now);
            (arrival, urgent)
        };
        if let Some(feedback) = urgent {
            framelink::send_feedback(&conn, feedback);
        }
        match arrival {
            pacer::Arrival::Decode => {}
            pacer::Arrival::SkipGap => {
                telemetry.record_receiver_skip(false);
                continue;
            }
            pacer::Arrival::SkipBacklog => {
                telemetry.record_receiver_skip(true);
                // Frames are still arriving while the decoder queue is full:
                // keep the stall watchdog advancing so a wedged GPU decoder
                // still triggers fallback to software.
                if progress
                    .as_ref()
                    .is_some_and(|p| p.lock().unwrap().input(Instant::now()))
                {
                    return Err(PlaybackStalled.into());
                }
                continue;
            }
        }
        if progress
            .as_ref()
            .is_some_and(|p| p.lock().unwrap().input(Instant::now()))
        {
            return Err(PlaybackStalled.into());
        }
        let (pts, late) = playout.stamp_video(frame.timestamp_us);

        telemetry.record_video_frame(frame.data.len(), late, frame.host, frame.transfer, backlog);
        telemetry.decoding_started(pts.nseconds(), Instant::now());

        let mut buffer = gst::Buffer::from_slice(frame.data);
        {
            let b = buffer.get_mut().unwrap();
            b.set_pts(pts);
            if !frame.keyframe {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        src.push_buffer(buffer).context("video playback stopped")?;
    }
    Ok(())
}

/// Frames waiting in `src` for the decoder. GStreamer before 1.20 can't say.
fn queued_frames(src: &AppSrc) -> usize {
    static HAS_PROP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*HAS_PROP.get_or_init(|| src.find_property("current-level-buffers").is_some()) {
        return 0;
    }
    src.property::<u64>("current-level-buffers") as usize
}

/// Aborts a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn receive_pointer(
    conn: quinn::Connection,
    shapes: tokio::sync::oneshot::Receiver<quinn::RecvStream>,
    proxy: EventLoopProxy<UserEvent>,
) {
    let Ok(mut recv) = shapes.await else {
        return;
    };
    loop {
        match proto::read_msg::<proto::Cursor>(&mut recv).await {
            Ok(Some(msg)) => {
                if proxy
                    .send_event(UserEvent::Pointer(conn.stable_id(), msg))
                    .is_err()
                {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                log::debug!("pointer shapes stopped: {e:#}");
                return;
            }
        }
    }
}

async fn receive_gamepad_rumble(
    stream: tokio::sync::oneshot::Receiver<quinn::RecvStream>,
    tx: mpsc::UnboundedSender<GamepadRumble>,
) {
    let Ok(mut recv) = stream.await else {
        return;
    };
    loop {
        match proto::read_msg::<GamepadRumble>(&mut recv).await {
            Ok(Some(msg)) => {
                if tx.send(msg).is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                log::debug!("controller rumble stopped: {e:#}");
                return;
            }
        }
    }
}

/// Maximum consecutive missing audio packets to conceal with PLC.
const MAX_PLC_FRAMES: u64 = 6;

/// How many Opus packets of `frame_us` were lost between `prev_ts` and `ts`,
/// or `None` if the packet is out of order or a duplicate (`ts <= prev_ts`).
fn missing_audio_frames(prev_ts: u64, ts: u64, frame_us: u64) -> Option<u64> {
    if ts <= prev_ts || frame_us == 0 {
        return None;
    }
    let delta = ts - prev_ts;
    // Ignore normal pacing jitter (< 1.5 frames) and long silences (> 200 ms).
    let jitter = frame_us + frame_us / 2;
    if !(jitter..=200_000).contains(&delta) {
        return Some(0);
    }
    let missing = ((delta + frame_us / 2) / frame_us).saturating_sub(1);
    Some(missing.min(MAX_PLC_FRAMES))
}

/// Keeps only the freshest packets from a burst of already-queued datagrams so
/// startup or stall backlogs don't fill the audio sink. `max_keep` is the
/// profile's audio queue in 10 ms packets; `None` keeps the whole burst
/// (playout delay). Returns `(kept, dropped_any)`.
fn trim_audio_burst<T>(burst: &[T], first_burst: bool, max_keep: Option<usize>) -> (&[T], bool) {
    let Some(limit) = max_keep else {
        return (burst, false);
    };
    if burst.is_empty() {
        return (burst, false);
    }
    let keep = if first_burst { 1 } else { limit.max(1) };
    if burst.len() > keep {
        (&burst[burst.len() - keep..], true)
    } else {
        (burst, false)
    }
}

/// Reads one datagram asynchronously into `burst`, then drains any additional
/// datagrams already queued in the connection's receive buffer without blocking.
async fn read_audio_burst(conn: &quinn::Connection, burst: &mut Vec<bytes::Bytes>) -> bool {
    burst.clear();
    let Ok(first) = conn.read_datagram().await else {
        return false;
    };
    burst.push(first);
    while let Some(next) = std::future::poll_fn(|cx| {
        let fut = conn.read_datagram();
        tokio::pin!(fut);
        match std::future::Future::poll(fut, cx) {
            std::task::Poll::Ready(Ok(d)) => std::task::Poll::Ready(Some(d)),
            std::task::Poll::Ready(Err(_)) | std::task::Poll::Pending => {
                std::task::Poll::Ready(None)
            }
        }
    })
    .await
    {
        burst.push(next);
    }
    true
}

async fn receive_audio(
    conn: quinn::Connection,
    src: AppSrc,
    playout: Arc<Playout>,
    telemetry: Arc<ViewerTelemetry>,
    profile: Profile,
) {
    let frame_us = profile.audio_frame_us();
    let frame_ms = (frame_us / 1_000).max(1);
    let max_keep = if profile.playback_policy().playout_delay_ms > 0 {
        None
    } else {
        Some((profile.playback_policy().audio_queue_ms / frame_ms) as usize)
    };
    let mut prev_ts: Option<u64> = None;
    let mut burst = Vec::with_capacity(8);
    while read_audio_burst(&conn, &mut burst).await {
        let (packets, dropped) = trim_audio_burst(&burst, prev_ts.is_none(), max_keep);
        if dropped {
            telemetry.record_audio_burst_trim((burst.len() - packets.len()) as u64);
            // We intentionally skipped stale queued packets to catch up to live;
            // don't synthesize PLC gaps for them.
            prev_ts = None;
        }
        for datagram in packets {
            let Some((ts, _)) = proto::decode_audio(datagram) else {
                continue;
            };
            if let Some(prev) = prev_ts {
                let Some(missing) = missing_audio_frames(prev, ts, frame_us) else {
                    continue;
                };
                if missing > 0 {
                    telemetry.record_audio_plc(missing);
                    let mut gap = gst::Buffer::new();
                    {
                        let b = gap.get_mut().unwrap();
                        b.set_pts(playout.stamp_audio(prev + frame_us));
                        b.set_duration(gst::ClockTime::from_useconds(missing * frame_us));
                        b.set_flags(gst::BufferFlags::GAP);
                    }
                    if src.push_buffer(gap).is_err() {
                        return;
                    }
                }
            }
            prev_ts = Some(ts);
            let mut buffer = gst::Buffer::from_slice(datagram.slice(8..));
            {
                let b = buffer.get_mut().unwrap();
                b.set_pts(playout.stamp_audio(ts));
                b.set_duration(gst::ClockTime::from_useconds(frame_us));
            }
            if src.push_buffer(buffer).is_err() {
                return;
            }
        }
    }
}

/// Folds one input event into `out`, coalescing adjacent pointer motion, wheel
/// notches, and analog-only controller updates without reordering clicks/keys.
pub(crate) fn push_merged_motion(out: &mut Vec<Input>, msg: Input) {
    match (out.last_mut(), msg) {
        (Some(Input::MouseRel { dx, dy }), Input::MouseRel { dx: x, dy: y }) => {
            *dx = dx.saturating_add(x);
            *dy = dy.saturating_add(y);
        }
        (Some(Input::Scroll { dx, dy }), Input::Scroll { dx: x, dy: y }) => {
            *dx = dx.saturating_add(x);
            *dy = dy.saturating_add(y);
        }
        (Some(last @ Input::MouseAbs { .. }), msg @ Input::MouseAbs { .. }) => *last = msg,
        (
            Some(Input::GamepadState { id, state: prev }),
            Input::GamepadState { id: next_id, state },
        ) if *id == next_id && prev.buttons == state.buttons => {
            *prev = state;
        }
        (_, msg) => out.push(msg),
    }
}

/// Folds runs of pointer motion, wheel notches, and analog-only controller
/// updates that piled up while the stream was busy, so a fast mouse, wheel,
/// or stick can't build a backlog. Nothing moves across a click, key, text or
/// button change, so their order and positions hold.
#[cfg(test)]
pub(crate) fn merge_motion(queued: impl IntoIterator<Item = Input>) -> Vec<Input> {
    let mut out = Vec::new();
    for msg in queued {
        push_merged_motion(&mut out, msg);
    }
    out
}

pub(crate) async fn send_input(conn: quinn::Connection, mut rx: mpsc::UnboundedReceiver<Input>) {
    let result = async {
        let mut send = conn.open_uni().await?;
        // Input goes ahead of anything else this viewer sends, such as files
        // dropped on the window.
        let _ = send.set_priority(INPUT_PRIORITY);
        let mut merged = Vec::with_capacity(16);
        let mut wire_buf = Vec::with_capacity(256);
        while let Some(first) = rx.recv().await {
            merged.clear();
            push_merged_motion(&mut merged, first);
            while let Ok(msg) = rx.try_recv() {
                push_merged_motion(&mut merged, msg);
            }
            proto::write_msgs_into(&mut send, &merged, &mut wire_buf).await?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = result.await {
        log::debug!("input stream closed: {e:#}");
    }
}

/// Sends files dropped on the window, one at a time, on the session connection.
/// A file cut off when the session ends continues when it is dropped again.
async fn send_dropped(
    conn: quinn::Connection,
    host: String,
    features: FileFeatures,
    mut rx: mpsc::UnboundedReceiver<PathBuf>,
    proxy: EventLoopProxy<UserEvent>,
) {
    while let Some(path) = rx.recv().await {
        transfer::send_files(&conn, &host, std::slice::from_ref(&path), features.resume).await;
        let _ = proxy.send_event(UserEvent::FileDone(conn.stable_id()));
    }
}

/// Reports connection health and hands snapshots to the non-blocking
/// `PerformanceReporter` for local persistence and optional forwarding.
async fn report(
    conn: quinn::Connection,
    telemetry: Arc<ViewerTelemetry>,
    context: performance::SessionContext,
    video_size: Arc<AtomicU64>,
    proxy: EventLoopProxy<UserEvent>,
) {
    const EVERY: Duration = Duration::from_secs(5);
    let destination = crate::settings::Settings::read()
        .ok()
        .and_then(|settings| settings.performance_destination);
    // Persist / forward only when a master is configured. The 5 s tick still
    // feeds the HUD and launcher SessionStats without opening a JSONL file.
    let reporter = destination.map(|destination| {
        let performance_log = performance::Log::local().ok();
        performance::PerformanceReporter::start(performance_log, Some(destination))
    });
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut last = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = conn.closed() => return,
        }
        let now = tokio::time::Instant::now();
        let elapsed = now.saturating_duration_since(last);
        last = now;
        let path_stats = conn.stats().path;
        let mut snapshot = telemetry.take_snapshot(
            elapsed,
            QuicPathRaw {
                rtt: path_stats.rtt,
                min_rtt: path_stats.min_rtt,
                cwnd: path_stats.cwnd,
                lost_packets: path_stats.lost_packets,
                sent_packets: path_stats.sent_packets,
                congestion_events: path_stats.congestion_events,
            },
        );
        let mut ctx = context.clone();
        let (w, h) = unpack_size(video_size.load(Ordering::Relaxed));
        if w > 0 && h > 0 {
            ctx.resolution = Some(format!("{w}x{h}"));
        }
        snapshot
            .sample
            .details
            .get_or_insert_with(|| Box::new(performance::TelemetryDetails::default()))
            .context = ctx;

        let sample = snapshot.sample;
        let _ = proxy.send_event(UserEvent::StatsSample(
            conn.stable_id(),
            Some(sample.clone()),
        ));
        let summary = sample.describe();
        log::info!("{summary}");
        crate::events::emit(&crate::events::ChildEvent::SessionStats {
            fps: sample.received_fps,
            mbit_per_sec: sample.video_mbit_per_sec,
            rtt_ms: sample.rtt_ms,
            summary,
        });
        if snapshot.has_frames
            && let Some(reporter) = &reporter
        {
            reporter.submit(sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_stopped_reason_is_the_restart_close() {
        assert!(is_host_restart_reason(0, b"host stopped"));
        assert!(!is_host_restart_reason(0, b"bye"));
        assert!(!is_host_restart_reason(0, b"desktop session ended"));
        assert!(!is_host_restart_reason(1, b"host stopped"));
    }

    #[test]
    fn quit_command_ends_the_session() {
        match command_event("quit") {
            Some(UserEvent::Ended(reason)) => assert_eq!(reason, "closed"),
            other => panic!("expected Ended, got {other:?}"),
        }
        assert!(command_event("not-a-command").is_none());
    }

    #[test]
    fn pointer_motion_waiting_to_be_sent_is_merged() {
        let queued = vec![
            Input::MouseRel { dx: 3, dy: -1 },
            Input::MouseRel { dx: 4, dy: 2 },
            Input::MouseRel { dx: -1, dy: 0 },
            Input::MouseAbs { x: 0.1, y: 0.2 },
            Input::MouseAbs { x: 0.3, y: 0.4 },
            Input::Scroll { dx: 0, dy: 1 },
            Input::Scroll { dx: 1, dy: 2 },
            Input::Scroll { dx: 0, dy: -1 },
        ];
        assert_eq!(
            merge_motion(queued),
            vec![
                Input::MouseRel { dx: 6, dy: 1 },
                Input::MouseAbs { x: 0.3, y: 0.4 },
                Input::Scroll { dx: 1, dy: 2 },
            ]
        );
    }

    #[test]
    fn letterbox_motion_stays_off_the_remote_screen() {
        let window = PhysicalSize::new(1000, 500);
        let center = video_fraction(PhysicalPosition::new(500.0, 250.0), window, 1920, 1080);
        assert_eq!(center, Some((0.5, 0.5)));
        let bar = video_fraction(PhysicalPosition::new(20.0, 250.0), window, 1920, 1080);
        assert_eq!(bar, None);
        let above = video_fraction(PhysicalPosition::new(500.0, 10.0), window, 1920, 500);
        assert_eq!(above, None);
    }

    #[test]
    fn software_decoder_is_named_in_the_window_title() {
        assert_eq!(
            software_playback_note("avdec_h264", "glimagesink"),
            " — software decode"
        );
        assert_eq!(
            software_playback_note("openh264dec", "glimagesink"),
            " — software decode"
        );
        assert_eq!(
            software_playback_note("avdec_h264", "ximagesink"),
            " — software decode & display"
        );
        assert_eq!(
            software_playback_note("nvh264dec", "ximagesink"),
            " — software display"
        );
        assert_eq!(software_playback_note("nvh264dec", "glimagesink"), "");
        assert_eq!(software_playback_note("vah264dec", "glimagesink"), "");
    }

    #[test]
    fn playback_route_recovery_handles_gpu_overload_and_transient_errors() {
        let make_routes = || -> VecDeque<media::PlaybackRoute> {
            media::build_playback_routes(
                &["nvh264dec", "vulkanh264dec", "avdec_h264"],
                &["glimagesink", "ximagesink"],
                None,
            )
            .into()
        };

        // Startup failure before any frame: try the next hardware decoder.
        let mut startup = make_routes();
        assert_eq!(
            advance_playback_route(&mut startup, false),
            PlaybackRecovery::Fallback {
                failed: media::PlaybackRoute {
                    decoder: "nvh264dec".into(),
                    sink: "glimagesink".into(),
                }
            }
        );
        assert_eq!(startup[0].decoder, "vulkanh264dec");

        // Mid-session failure after frames were flowing (GPU overloaded):
        // skip other GPU decoders and jump straight to software.
        let mut overload = make_routes();
        assert_eq!(
            advance_playback_route(&mut overload, true),
            PlaybackRecovery::Fallback {
                failed: media::PlaybackRoute {
                    decoder: "nvh264dec".into(),
                    sink: "glimagesink".into(),
                }
            }
        );
        assert_eq!(overload[0].decoder, "avdec_h264");
        assert_eq!(overload[0].sink, "glimagesink");

        // If the GPU sink also fails, drop to software decode + software sink.
        assert_eq!(
            advance_playback_route(&mut overload, false),
            PlaybackRecovery::Fallback {
                failed: media::PlaybackRoute {
                    decoder: "avdec_h264".into(),
                    sink: "glimagesink".into(),
                }
            }
        );
        assert_eq!(overload[0].decoder, "avdec_h264");
        assert_eq!(overload[0].sink, "ximagesink");

        // On the final route, retry after a transient error if it had already
        // produced frames, but give up if it fails before producing any frame.
        assert_eq!(
            advance_playback_route(&mut overload, true),
            PlaybackRecovery::RetryCurrent
        );
        assert_eq!(
            advance_playback_route(&mut overload, false),
            PlaybackRecovery::GiveUp
        );
    }

    #[test]
    fn merging_never_moves_motion_across_clicks_or_keys() {
        let click = |down| Input::Button {
            button: MouseButton::Left,
            down,
        };
        let queued = vec![
            Input::MouseRel { dx: 1, dy: 1 },
            click(true),
            Input::MouseRel { dx: 2, dy: 2 },
            Input::MouseRel { dx: 3, dy: 3 },
            click(false),
            Input::MouseAbs { x: 0.5, y: 0.5 },
            Input::Text { text: "a".into() },
            Input::MouseAbs { x: 0.6, y: 0.6 },
        ];
        assert_eq!(
            merge_motion(queued),
            vec![
                Input::MouseRel { dx: 1, dy: 1 },
                click(true),
                Input::MouseRel { dx: 5, dy: 5 },
                click(false),
                Input::MouseAbs { x: 0.5, y: 0.5 },
                Input::Text { text: "a".into() },
                Input::MouseAbs { x: 0.6, y: 0.6 },
            ]
        );
    }

    #[test]
    fn gamepad_analog_updates_merge_without_dropping_button_changes() {
        use crate::proto::{GamepadState, gamepad_buttons as btn};

        let analog1 = GamepadState {
            left_x: 1000,
            ..Default::default()
        };
        let analog2 = GamepadState {
            left_x: 4000,
            right_trigger: 120,
            ..Default::default()
        };
        let pressed = GamepadState {
            buttons: btn::SOUTH,
            left_x: 4000,
            ..Default::default()
        };
        let released = GamepadState {
            buttons: 0,
            left_x: 4000,
            ..Default::default()
        };
        let other_pad = GamepadState {
            left_y: 8000,
            ..Default::default()
        };
        let queued = vec![
            Input::GamepadState {
                id: 0,
                state: analog1,
            },
            Input::GamepadState {
                id: 0,
                state: analog2,
            },
            Input::GamepadState {
                id: 0,
                state: pressed,
            },
            Input::GamepadState {
                id: 0,
                state: released,
            },
            Input::GamepadState {
                id: 1,
                state: other_pad,
            },
        ];
        assert_eq!(
            merge_motion(queued),
            vec![
                Input::GamepadState {
                    id: 0,
                    state: analog2,
                },
                Input::GamepadState {
                    id: 0,
                    state: pressed,
                },
                Input::GamepadState {
                    id: 0,
                    state: released,
                },
                Input::GamepadState {
                    id: 1,
                    state: other_pad,
                },
            ]
        );
    }

    #[test]
    fn playback_stall_requires_sustained_input_without_output() {
        let began = Instant::now();
        let mut progress = PlaybackProgress::default();
        for seconds in 0..=8 {
            let stalled = progress.input(began + Duration::from_secs(seconds));
            assert_eq!(stalled, seconds == 8);
        }
        progress.output();
        assert!(!progress.input(began + Duration::from_secs(9)));
        assert!(!progress.input(began + Duration::from_secs(30)));
        assert!(!progress.input(began + Duration::from_secs(31)));
    }

    #[tokio::test]
    async fn update_wait_ends_when_the_host_keeps_the_stream_open() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("no viewer")?.await?;
            let (_send, mut recv) = conn.accept_bi().await?;
            assert!(matches!(
                proto::read_msg::<Hello>(&mut recv).await?,
                Some(Hello {
                    request: Request::Update,
                    ..
                })
            ));
            conn.closed().await;
            anyhow::Ok(())
        });
        let error = request_update_within(addr, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error:#}");
        tokio::time::timeout(Duration::from_secs(2), host).await???;
        Ok(())
    }

    /// An attempt that finishes after `after_ms` with a path `name` whose
    /// round trip is `rtt_ms`, or fails when `rtt_ms` is `None`.
    fn attempt(
        set: &mut tokio::task::JoinSet<Result<(&'static str, Duration)>>,
        name: &'static str,
        after_ms: u64,
        rtt_ms: Option<u64>,
    ) {
        set.spawn(async move {
            tokio::time::sleep(Duration::from_millis(after_ms)).await;
            match rtt_ms {
                Some(ms) => Ok((name, Duration::from_millis(ms))),
                None => Err(anyhow!("{name} did not answer")),
            }
        });
    }

    #[tokio::test]
    async fn quickest_ranked_prefers_wired_ethernet_over_faster_wifi() {
        let mut set = tokio::task::JoinSet::new();
        // Wi-Fi (tier 10) answers immediately with lower RTT than Ethernet (tier 0).
        set.spawn(async { (10u8, Ok(("wifi", 10u8, Duration::from_millis(1)))) });
        set.spawn(async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            (0u8, Ok(("ethernet", 0u8, Duration::from_millis(5))))
        });
        let mut pending = vec![10u8, 0u8];
        let opened = quickest_ranked(
            set,
            Duration::from_millis(250),
            &mut pending,
            true,
            |(_, tier, rtt)| (*tier, *rtt),
        )
        .await
        .unwrap();
        assert_eq!(opened[0].0, "ethernet");
    }

    #[tokio::test]
    async fn quickest_ranked_returns_immediately_when_top_tier_ethernet_answers_first() {
        let mut set = tokio::task::JoinSet::new();
        set.spawn(async { (0u8, Ok(("ethernet", 0u8, Duration::from_millis(2)))) });
        set.spawn(async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            (10u8, Ok(("wifi", 10u8, Duration::from_millis(1))))
        });
        let mut pending = vec![0u8, 10u8];
        let start = Instant::now();
        let opened = quickest_ranked(
            set,
            Duration::from_secs(2),
            &mut pending,
            true,
            |(_, tier, rtt)| (*tier, *rtt),
        )
        .await
        .unwrap();
        assert_eq!(opened[0].0, "ethernet");
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn quicker_path_answering_later_still_wins() {
        let mut set = tokio::task::JoinSet::new();
        attempt(&mut set, "wifi", 0, Some(60));
        attempt(&mut set, "cable", 40, Some(1));
        let opened = quickest(set, Duration::from_millis(300), |(_, rtt)| *rtt)
            .await
            .unwrap();
        let names: Vec<_> = opened.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["cable", "wifi"]);
    }

    #[tokio::test]
    async fn does_not_wait_past_the_grace_period() {
        let mut set = tokio::task::JoinSet::new();
        attempt(&mut set, "wifi", 0, Some(60));
        attempt(&mut set, "stuck", 5_000, Some(1));
        let started = std::time::Instant::now();
        let opened = quickest(set, Duration::from_millis(50), |(_, rtt)| *rtt)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].0, "wifi");
    }

    #[tokio::test]
    async fn failures_before_a_success_are_skipped() {
        let mut set = tokio::task::JoinSet::new();
        attempt(&mut set, "down", 0, None);
        attempt(&mut set, "cable", 20, Some(1));
        let opened = quickest(set, Duration::from_millis(50), |(_, rtt)| *rtt)
            .await
            .unwrap();
        assert_eq!(opened[0].0, "cable");
    }

    #[test]
    fn offset_window_tracks_clock_drift_without_unbounded_jitter() {
        let mut w = SlidingMin::default();
        let sec = 1_000_000_000u64;
        // Clock drifts upward by 1 ms every second for 30 seconds.
        for s in 0..=30 {
            let offset = (s as i64) * 1_000_000;
            let best = w.add(s * sec, offset);
            let jitter_ms = (offset - best) / 1_000_000;
            // Sliding 10-20 s window keeps drift-induced error bounded instead
            // of climbing linearly forever.
            assert!(jitter_ms <= 20, "at {s}s jitter was {jitter_ms} ms");
        }
        // At 30 s, floor has moved well past 0.
        let floor_ms = w.add(30 * sec, 30_000_000) / 1_000_000;
        assert!(floor_ms >= 10, "floor stayed stale at {floor_ms} ms");
    }

    #[test]
    fn detects_missing_and_out_of_order_audio_packets() {
        let work = 10_000;
        assert_eq!(missing_audio_frames(100_000, 100_000, work), None);
        assert_eq!(missing_audio_frames(100_000, 90_000, work), None);
        assert_eq!(missing_audio_frames(100_000, 110_000, work), Some(0));
        assert_eq!(missing_audio_frames(100_000, 114_000, work), Some(0));
        assert_eq!(missing_audio_frames(100_000, 120_000, work), Some(1));
        assert_eq!(missing_audio_frames(100_000, 140_000, work), Some(3));
        assert_eq!(
            missing_audio_frames(100_000, 200_000, work),
            Some(MAX_PLC_FRAMES)
        );
        assert_eq!(missing_audio_frames(100_000, 500_000, work), Some(0));
        // Game packets are 5 ms. A 10 ms jump is one lost packet, not jitter.
        let game = 5_000;
        assert_eq!(missing_audio_frames(100_000, 107_000, game), Some(0));
        assert_eq!(missing_audio_frames(100_000, 110_000, game), Some(1));
        assert_eq!(missing_audio_frames(100_000, 120_000, game), Some(3));
    }

    #[test]
    fn trims_stale_audio_bursts_in_low_latency_mode() {
        let burst = [1, 2, 3, 4, 5];
        assert_eq!(trim_audio_burst(&burst, true, Some(2)), (&[5][..], true));
        assert_eq!(
            trim_audio_burst(&burst, false, Some(2)),
            (&[4, 5][..], true)
        );
        assert_eq!(
            trim_audio_burst(&[1, 2], false, Some(2)),
            (&[1, 2][..], false)
        );
        assert_eq!(
            trim_audio_burst(&burst, false, Some(8)),
            (&burst[..], false)
        );
        assert_eq!(trim_audio_burst(&burst, true, None), (&burst[..], false));
    }

    #[test]
    fn shortcut_modifiers_release_held_keys_and_suppress_duplicate_keyups() {
        let mut mods = ShortcutModifiers::default();
        assert!(mods.observe(KeyCode::ControlLeft, true));
        assert!(mods.observe(KeyCode::AltLeft, true));
        // Shortcut fires: only held Ctrl/Alt keys are released.
        assert_eq!(
            mods.take_held(),
            vec![KeyCode::ControlLeft, KeyCode::AltLeft]
        );
        // Physical releases afterwards are suppressed since host already got them.
        assert!(!mods.observe(KeyCode::ControlLeft, false));
        assert!(!mods.observe(KeyCode::AltLeft, false));
        // Unrelated keys always pass through.
        assert!(mods.observe(KeyCode::KeyW, true));
        assert!(mods.observe(KeyCode::KeyW, false));
    }

    #[test]
    fn audio_gap_bridge_triggers_opus_packet_loss_concealment() -> Result<()> {
        use gstreamer_app::AppSink;

        media::init()?;
        // Encode 10 real 10 ms Opus frames using GStreamer.
        let enc = Pipe::parse(
            "audiotestsrc num-buffers=10 samplesperbuffer=480 \
             ! audio/x-raw,rate=48000,channels=2 \
             ! opusenc frame-size=10 ! appsink name=sink sync=false",
        )?;
        let enc_sink: AppSink = enc.get("sink")?.downcast().unwrap();
        enc.pipeline.set_state(gst::State::Playing)?;
        let mut packets = Vec::new();
        while let Some(sample) = enc_sink.try_pull_sample(gst::ClockTime::from_seconds(2)) {
            let map = sample.buffer().unwrap().map_readable()?;
            packets.push(map.as_slice().to_vec());
        }
        drop(enc);
        assert!(packets.len() >= 10);
        packets.truncate(10);

        // Decode with our GAP bridge, dropping packets 4 and 5 (20 ms gap).
        let dec_pipe = Pipe::parse(
            "appsrc name=src format=time \
             caps=audio/x-opus,channel-mapping-family=0,channels=2,rate=48000 \
             ! opusdec name=dec plc=true ! fakesink sync=false",
        )?;
        let src = appsrc(&dec_pipe)?;
        attach_audio_gap_bridge(&src)?;
        dec_pipe.pipeline.set_state(gst::State::Playing)?;

        for (i, data) in packets.into_iter().enumerate() {
            if i == 4 || i == 5 {
                continue;
            }
            if i == 6 {
                let mut gap = gst::Buffer::new();
                {
                    let b = gap.get_mut().unwrap();
                    b.set_pts(gst::ClockTime::from_mseconds(40));
                    b.set_duration(gst::ClockTime::from_mseconds(20));
                    b.set_flags(gst::BufferFlags::GAP);
                }
                src.push_buffer(gap)?;
            }
            let mut buf = gst::Buffer::from_slice(data);
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_mseconds(i as u64 * 10));
                b.set_duration(gst::ClockTime::from_mseconds(10));
            }
            src.push_buffer(buf)?;
        }
        src.end_of_stream()?;
        let bus = dec_pipe.pipeline.bus().unwrap();
        let _ = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );

        let dec = dec_pipe.get("dec")?;
        let stats: gst::Structure = dec.property("stats");
        let num_gap = stats.get::<u64>("num-gap")?;
        let plc_samples = stats.get::<u64>("plc-num-samples")?;
        assert!(num_gap >= 1, "expected GAP event to reach opusdec: {stats}");
        assert!(
            plc_samples > 0,
            "expected opusdec to conceal lost samples: {stats}"
        );
        Ok(())
    }

    #[test]
    fn captured_mouse_stops_coalescing_and_then_restores_it() {
        let mut saved = None;
        assert_eq!(super::next_coalescing(&mut saved, true, true), Some(false));
        assert_eq!(saved, Some(true));
        assert_eq!(super::next_coalescing(&mut saved, false, true), None);
        assert_eq!(super::next_coalescing(&mut saved, false, false), Some(true));
        assert_eq!(saved, None);
        assert_eq!(super::next_coalescing(&mut saved, false, false), None);

        assert_eq!(super::next_coalescing(&mut saved, false, true), Some(false));
        assert_eq!(
            super::next_coalescing(&mut saved, false, false),
            Some(false)
        );
    }

    #[tokio::test]
    async fn taken_over_reason_extracts_message_only_for_takeover_close_code() -> Result<()> {
        let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let client_ep = net::client()?;

        let accept = tokio::spawn({
            let server = server.clone();
            async move { anyhow::Ok(server.accept().await.context("no client")?.await?) }
        });
        let conn = open(&client_ep, addr).await?;
        let server_conn = accept.await??;
        assert_eq!(taken_over_reason(&conn), None);

        server_conn.close(proto::TAKEN_OVER.into(), b"macbook took over this desktop");
        let _ = conn.closed().await;
        assert_eq!(
            taken_over_reason(&conn).as_deref(),
            Some("macbook took over this desktop")
        );

        let accept = tokio::spawn({
            let server = server.clone();
            async move { anyhow::Ok(server.accept().await.context("no client")?.await?) }
        });
        let conn = open(&client_ep, addr).await?;
        let server_conn = accept.await??;
        server_conn.close(0u32.into(), b"desktop session ended");
        let _ = conn.closed().await;
        assert_eq!(taken_over_reason(&conn), None);
        Ok(())
    }

    /// A saved LAN address that is never heard from.
    async fn silent() -> Result<&'static str> {
        std::future::pending().await
    }

    #[tokio::test]
    async fn saved_lan_that_answers_never_pairs_over_tailscale() {
        let got = race_lan(
            async { Ok("saved") },
            LAN_HEAD_START,
            async { panic!("paired although the saved LAN answered") },
            |_: &()| false,
            |_| async { Ok("fresh") },
        )
        .await;
        assert_eq!(got.unwrap(), "saved");
    }

    #[tokio::test]
    async fn fresh_pairing_wins_while_the_saved_address_is_silent() {
        for moved in [false, true] {
            let got = race_lan(
                silent(),
                Duration::ZERO,
                async { Ok("pairing") },
                |_| moved,
                |paired| async move { Ok(paired) },
            )
            .await;
            assert_eq!(got.unwrap(), "pairing");
        }
    }

    #[tokio::test]
    async fn saved_lan_that_fails_at_once_does_not_wait_for_the_head_start() {
        let got = race_lan(
            async { bail!("another certificate") },
            Duration::MAX,
            async { Ok(()) },
            |_| false,
            |_| async { Ok("fresh") },
        )
        .await;
        assert_eq!(got.unwrap(), "fresh");
    }

    #[tokio::test]
    async fn slow_saved_lan_still_wins_when_the_fresh_pairing_fails() {
        // Fails before the host answers, then after.
        for reachable in [false, true] {
            let (failed, wait) = tokio::sync::oneshot::channel::<()>();
            let got = race_lan(
                async {
                    let _ = wait.await;
                    Ok("saved")
                },
                Duration::ZERO,
                async {
                    ensure!(reachable, "Tailscale is down");
                    Ok(failed)
                },
                |_| false,
                |failed| async move {
                    std::mem::drop(failed);
                    bail!("no answer")
                },
            )
            .await;
            assert_eq!(got.unwrap(), "saved");
        }
    }

    #[tokio::test]
    async fn superseded_saved_address_is_not_waited_for() {
        let got = race_lan(
            silent(),
            Duration::ZERO,
            async { Ok(()) },
            |_| true,
            |_| async { bail!("no shared LAN") },
        )
        .await;
        assert_eq!(got.unwrap_err().to_string(), "no shared LAN");
    }

    #[tokio::test]
    async fn pairing_failure_is_reported_when_both_lan_attempts_fail() {
        let got = race_lan::<&str, (), _>(
            async {
                tokio::task::yield_now().await;
                bail!("saved address is silent")
            },
            Duration::ZERO,
            async { bail!("Tailscale is down") },
            |_| false,
            |_| silent(),
        )
        .await;
        assert_eq!(got.unwrap_err().to_string(), "Tailscale is down");
    }

    /// The host replaces its oldest key when it answers, so an answer nobody
    /// waits for any more still has to be received and saved.
    #[tokio::test]
    async fn pairing_the_host_was_asked_for_finishes_after_losing_the_race() -> Result<()> {
        let (server, certificate) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let (asked, was_asked) = tokio::sync::oneshot::channel();
        let (abandoned, was_abandoned) = tokio::sync::oneshot::channel::<()>();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("no client")?.await?;
            let (mut send, mut recv) = conn.accept_bi().await?;
            proto::read_hello(&mut recv).await?.context("no hello")?;
            let _ = asked.send(());
            let _ = was_abandoned.await;
            let pair = proto::LanPair {
                addresses: Vec::new(),
                certificate: certificate.to_vec(),
                ticket: Default::default(),
            };
            // No key, so the viewer writes nothing to this user's settings.
            let access = proto::LanAccess::default();
            proto::write_msg_with(&mut send, &Reply::LanPair(pair), &access).await?;
            anyhow::Ok(conn.closed().await)
        });
        let endpoint = net::client()?;
        let target = Located {
            tailnet: Some(addr),
            node: None,
            saved: None,
            port: addr.port(),
        };
        tokio::select! {
            _ = pair_and_remember(&endpoint, &target) => bail!("the host has not answered yet"),
            asked = was_asked => asked?,
        }
        let _ = abandoned.send(());
        let closed = tokio::time::timeout(Duration::from_secs(5), host).await???;
        assert!(closed.to_string().contains("LAN pairing done"), "{closed}");
        Ok(())
    }

    #[test]
    fn a_refused_probe_still_sends_its_close_from_one_thread() -> Result<()> {
        let one_thread = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        };
        // The host needs its own thread, so only the wait under test drives the client.
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let host = std::thread::spawn(move || {
            one_thread()?.block_on(async {
                let (server, _) = net::test_server("127.0.0.1:0".parse()?)?;
                addr_tx.send(server.local_addr()?)?;
                let conn = server.accept().await.context("no client")?.await?;
                let (mut send, _recv) = conn.accept_bi().await?;
                proto::write_msg(&mut send, &Reply::Refused("not yours".into())).await?;
                // Without the close, this ends with `TimedOut` instead.
                anyhow::Ok(conn.closed().await)
            })
        });
        let addr = addr_rx.recv()?;
        one_thread()?.block_on(async {
            let endpoint = net::client()?;
            let refused = probe(&endpoint, addr, None).await.err();
            assert_eq!(refused.context("not refused")?.to_string(), "not yours");
            send_last_closes(&endpoint).await;
            anyhow::Ok(())
        })?;
        match host.join().unwrap()? {
            quinn::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(&close.reason[..], b"probe done");
            }
            other => panic!("the host never got the close: {other}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn reports_the_last_error_when_nothing_answers() {
        let mut set = tokio::task::JoinSet::new();
        attempt(&mut set, "first", 0, None);
        attempt(&mut set, "second", 20, None);
        let err = quickest(set, Duration::from_millis(50), |(_, rtt)| *rtt)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "second did not answer");
    }

    #[test]
    fn game_mode_captures_mouse_automatically_and_recaptures_on_refocus() {
        let mut cap = MouseCapture::new(Profile::Game, false);
        assert!(cap.wants_capture());
        assert!(!cap.is_active());
        // Never leak absolute pointer coordinates while Game capture is pending.
        assert!(!cap.allow_absolute());
        assert!(!cap.allow_relative());

        // Focusing engages capture; if the first grab fails (e.g. X11 not mapped),
        // retry stays armed while MouseAbs stays suppressed.
        assert_eq!(cap.set_focused(true), Some(true));
        assert!(cap.should_retry_grab(false));
        assert!(!cap.allow_absolute());

        cap.set_active(true);
        assert!(!cap.should_retry_grab(false));
        assert!(cap.allow_relative());
        assert!(!cap.allow_absolute());

        // Losing focus releases OS grab without clearing Game mode capture intent.
        assert_eq!(cap.set_focused(false), Some(false));
        cap.set_active(false);
        assert!(!cap.allow_relative());
        assert!(cap.wants_capture());

        // Returning focus automatically re-captures.
        assert_eq!(cap.set_focused(true), Some(true));
        cap.set_active(true);
        assert!(cap.allow_relative());

        // Manual Ctrl+Alt+G releases capture and allows desktop MouseAbs until toggled again.
        assert_eq!(cap.toggle(), Some(false));
        cap.set_active(false);
        assert!(!cap.wants_capture());
        assert!(cap.allow_absolute());
        assert!(!cap.allow_relative());
        assert_eq!(cap.set_focused(true), None);

        // Toggling back on restores capture.
        assert_eq!(cap.toggle(), Some(true));
        cap.set_active(true);
        assert!(cap.allow_relative());
    }

    #[test]
    fn game_mode_captures_while_the_host_pointer_is_hidden() {
        let mut cap = MouseCapture::new(Profile::Game, false);
        assert_eq!(cap.set_focused(true), Some(true));
        cap.set_active(true);

        // The host's visible desktop pointer frees the mouse.
        assert!(cap.host_pointer(false));
        cap.set_active(false);
        assert!(!cap.wants_capture());
        assert!(cap.allow_absolute());

        // A game hiding its pointer to aim captures it again.
        assert!(cap.host_pointer(true));
        assert!(cap.wants_capture());
        assert!(!cap.allow_absolute());
        cap.set_active(true);

        // The same state again changes nothing.
        assert!(!cap.host_pointer(true));

        // Ctrl+Alt+G overrides until the host's pointer changes.
        assert_eq!(cap.toggle(), Some(false));
        cap.set_active(false);
        assert!(!cap.host_pointer(true));
        assert!(!cap.wants_capture());
        assert!(!cap.host_pointer(false));
        assert!(cap.host_pointer(true));
        assert!(cap.wants_capture());

        // A new connection's first shape counts as a change.
        cap.forget_host_pointer();
        assert!(!cap.host_pointer(true));
        assert!(cap.host_pointer(false));
    }

    #[test]
    fn game_mode_stays_captured_when_the_first_host_pointer_is_hidden() {
        let mut cap = MouseCapture::new(Profile::Game, false);
        assert!(!cap.host_pointer(true));
        assert!(cap.wants_capture());
    }

    #[test]
    fn work_mode_ignores_the_host_pointer() {
        let mut cap = MouseCapture::new(Profile::Work, false);
        assert!(!cap.host_pointer(true));
        assert!(!cap.wants_capture());
        let mut view = MouseCapture::new(Profile::Game, true);
        assert!(!view.host_pointer(true));
        assert!(!view.wants_capture());
    }

    #[test]
    fn work_mode_starts_uncaptured_and_releases_on_focus_loss() {
        let mut cap = MouseCapture::new(Profile::Work, false);
        assert!(!cap.wants_capture());
        assert!(cap.allow_absolute());
        assert!(!cap.allow_relative());
        assert_eq!(cap.set_focused(true), None);

        // Manual Ctrl+Alt+G captures relative mouse in Work mode.
        assert_eq!(cap.toggle(), Some(true));
        cap.set_active(true);
        assert!(cap.allow_relative());
        assert!(!cap.allow_absolute());

        // Losing focus ends manual capture in Work mode.
        assert_eq!(cap.set_focused(false), Some(false));
        cap.set_active(false);
        assert!(!cap.wants_capture());
        assert_eq!(cap.set_focused(true), None);
        assert!(cap.allow_absolute());
    }

    #[test]
    fn view_only_game_session_never_captures_mouse() {
        let mut cap = MouseCapture::new(Profile::Game, true);
        assert!(!cap.wants_capture());
        assert_eq!(cap.set_focused(true), None);
        assert_eq!(cap.toggle(), None);
        assert!(!cap.can_grab(false));
        assert!(!cap.allow_relative());
    }

    #[test]
    fn multipath_selects_ethernet_and_wifi_preferring_distinct_remote_nics() {
        use crate::traffic::Medium;

        let c_eth = Ipv4Addr::new(10, 77, 0, 1);
        let h_eth = Ipv4Addr::new(10, 77, 0, 2);
        let c_wifi = Ipv4Addr::new(192, 168, 1, 7);
        let h_wifi = Ipv4Addr::new(192, 168, 1, 8);

        // Separate subnets (direct Ethernet cable + Wi-Fi router).
        assert_eq!(
            select_multipath_indices(&[
                (c_eth, h_eth, Some(Medium::Ethernet)),
                (c_wifi, h_wifi, Some(Medium::WiFi)),
            ]),
            vec![0, 1]
        );

        // Same subnet where both client and host have Ethernet + Wi-Fi:
        // prefers pairing local Wi-Fi with host Wi-Fi instead of bottlenecking
        // on host Ethernet.
        let s_c_eth = Ipv4Addr::new(192, 168, 1, 10);
        let s_c_wifi = Ipv4Addr::new(192, 168, 1, 11);
        let s_h_eth = Ipv4Addr::new(192, 168, 1, 20);
        let s_h_wifi = Ipv4Addr::new(192, 168, 1, 21);
        assert_eq!(
            select_multipath_indices(&[
                (s_c_eth, s_h_eth, Some(Medium::Ethernet)),
                (s_c_eth, s_h_wifi, Some(Medium::Ethernet)),
                (s_c_wifi, s_h_eth, Some(Medium::WiFi)),
                (s_c_wifi, s_h_wifi, Some(Medium::WiFi)),
            ]),
            vec![0, 3]
        );

        // Same subnet where host only has one NIC: still pairs client Ethernet + Wi-Fi.
        assert_eq!(
            select_multipath_indices(&[
                (s_c_eth, s_h_eth, Some(Medium::Ethernet)),
                (s_c_wifi, s_h_eth, Some(Medium::WiFi)),
            ]),
            vec![0, 1]
        );

        // Single interface or same medium only: stays on one path.
        assert_eq!(
            select_multipath_indices(&[(c_eth, h_eth, Some(Medium::Ethernet))]),
            vec![0]
        );
        assert_eq!(
            select_multipath_indices(&[
                (s_c_eth, s_h_eth, Some(Medium::Ethernet)),
                (
                    Ipv4Addr::new(192, 168, 1, 12),
                    s_h_wifi,
                    Some(Medium::Ethernet)
                ),
            ]),
            vec![0]
        );
    }

    #[test]
    fn relative_motion_accumulator_preserves_fractions_and_ignores_non_finite() {
        let mut pending = (0.0, 0.0);
        assert_eq!(accumulate_relative_motion(&mut pending, (0.4, -0.6)), None);
        assert_eq!(
            accumulate_relative_motion(&mut pending, (0.7, -0.5)),
            Some((1, -1))
        );
        assert_eq!(
            accumulate_relative_motion(&mut pending, (f64::NAN, 10.0)),
            None
        );
        assert_eq!(
            accumulate_relative_motion(&mut pending, (f64::INFINITY, 0.0)),
            None
        );
        assert_eq!(
            accumulate_relative_motion(&mut pending, (2.0, -3.0)),
            Some((2, -3))
        );
    }

    #[test]
    fn fullscreen_defaults_on_for_game_mode_and_respects_overrides() {
        assert!(!default_fullscreen(Profile::Work, false, false));
        assert!(default_fullscreen(Profile::Work, true, false));
        assert!(!default_fullscreen(Profile::Work, false, true));

        assert!(default_fullscreen(Profile::Game, false, false));
        assert!(default_fullscreen(Profile::Game, true, false));
        assert!(!default_fullscreen(Profile::Game, false, true));
    }

    #[test]
    fn initial_window_size_enforces_minimum_and_respects_monitor_bounds() {
        let monitor = PhysicalSize::new(1920, 1080);
        let min = PhysicalSize::new(640, 360);

        let small_video = initial_window_size(PhysicalSize::new(320, 180), monitor, min);
        assert!(small_video.width >= min.width);
        assert!(small_video.height >= min.height);

        let full_hd = initial_window_size(PhysicalSize::new(1920, 1080), monitor, min);
        assert!(full_hd.width <= (monitor.width as f64 * 0.9).round() as u32);
        assert!(full_hd.height <= (monitor.height as f64 * 0.85).round() as u32);
        assert!(full_hd.width >= min.width);
        assert!(full_hd.height >= min.height);

        let tiny_monitor = PhysicalSize::new(500, 300);
        let capped = initial_window_size(PhysicalSize::new(320, 180), tiny_monitor, min);
        assert!(capped.width <= (tiny_monitor.width as f64 * 0.9).round() as u32);
        assert!(capped.height <= (tiny_monitor.height as f64 * 0.85).round() as u32);
    }

    #[test]
    fn text_fallback_input_sends_printable_text_when_host_supports_it() {
        let supported = InputFeatures { text: true };
        let unsupported = InputFeatures { text: false };

        assert_eq!(
            text_fallback_input(supported, ModifiersState::empty(), Some("hello")),
            Some(Input::Text {
                text: "hello".into()
            })
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::SHIFT, Some("A")),
            Some(Input::Text { text: "A".into() })
        );
        assert_eq!(
            text_fallback_input(unsupported, ModifiersState::empty(), Some("hello")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::CONTROL, Some("c")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::ALT, Some("x")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::SUPER, Some("v")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::empty(), Some("")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::empty(), Some("\u{1b}")),
            None
        );
        assert_eq!(
            text_fallback_input(supported, ModifiersState::empty(), None),
            None
        );
    }
}
