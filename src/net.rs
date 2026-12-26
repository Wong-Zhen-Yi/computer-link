//! QUIC endpoint setup.
//!
//! The host listens on every IPv4 address. Tailnet connections rely on
//! WireGuard for peer identity. LAN connections authenticate the host with a
//! certificate obtained over the tailnet, which the host keeps across restarts
//! so viewers can save it (`lan::saved`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::RootCertStore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};

use crate::proto::ALPN;

pub const CERT_NAME: &str = "ord";

/// A short LAN round trip needs less room for outstanding desktop video,
/// while still fitting a keyframe plus a couple of delta frames during bursts.
#[cfg(test)]
pub const LAN_DESKTOP_SEND_WINDOW: u64 = 512 * 1024;

/// How much a file or sync connection keeps unacknowledged. Nothing on it is
/// urgent, and 1 MB per round trip would cap a transfer at 20 MB/s over a
/// 50 ms Tailscale path.
pub const FILES_SEND_WINDOW: u64 = 64 * 1024 * 1024;

/// Target kernel UDP send/receive buffer size. A single 45 Mbit/s 60 fps frame
/// is ~96 KB (keyframes up to ~192 KB), and high-rate LAN file syncs benefit
/// from large UDP socket buffers to avoid kernel drops at multi-gigabit rates.
const UDP_SOCKET_BUFFER_CANDIDATES: &[usize] = &[
    8 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
];

fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: std::sync::OnceLock<Arc<CryptoProvider>> = std::sync::OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

/// What a connection carries, which sets how much it keeps in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Traffic {
    Desktop,
    /// A connection opened only to send files (`transfer::Target`).
    Files,
}

/// QUIC keepalive interval. Paths that stay silent are not idle.
const KEEP_ALIVE: Duration = Duration::from_secs(2);
/// How long a path may go without a received packet before QUIC drops it.
/// Twenty seconds covers a short hotel-Wi-Fi or relay blackhole; a dead peer
/// still ends inside that window, and the viewer then reconnects.
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Quinn's pacer emits a burst of `(window * 2 ms) / rtt`, and never more
/// than 256 packets. A game frame is larger than a 1 ms LAN's
/// bandwidth-delay product, so a small window trickles the frame out and the
/// decoder waits for the last packet. 400 KB reaches that 256-packet cap at a
/// couple of milliseconds of round trip, so the opening frames leave in one
/// burst and BBR measures the line rate instead of the trickle. Tailscale and
/// file transfers keep Quinn's default window: a wide burst there fills a
/// tunnel or a shared link.
const LAN_VIDEO_BURST: u64 = 400 * 1024;

/// The round trip assumed before the first one is measured. A lost handshake
/// packet is sent again after three of these, then twice as long each time.
/// Quinn assumes 333 ms, so one lost packet costs a second and three outlast
/// the viewer's 2 s LAN dial. The first acknowledgement replaces this guess, so
/// a slower LAN only gets a few spare handshake packets. Tailscale keeps
/// Quinn's value, because a relay really can be that far away.
const LAN_INITIAL_RTT: Duration = Duration::from_millis(30);

fn desktop_bbr(traffic: Traffic, tailnet: bool) -> quinn::congestion::BbrConfig {
    let mut bbr = quinn::congestion::BbrConfig::default();
    if traffic == Traffic::Desktop && !tailnet {
        bbr.initial_window(LAN_VIDEO_BURST);
    }
    bbr
}

fn transport(traffic: Traffic, tailnet: bool) -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()))
        .stream_receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024))
        .receive_window(quinn::VarInt::from_u32(64 * 1024 * 1024))
        // A small send buffer keeps congestion visible to the host, which then
        // drops frames instead of queueing seconds of video.
        .send_window(match traffic {
            Traffic::Desktop => 1024 * 1024,
            Traffic::Files => FILES_SEND_WINDOW,
        })
        // Keep datagram queues small so stale audio packets are dropped instead
        // of piling up behind video or while the viewer is starting playback.
        .datagram_receive_buffer_size(Some(8 * 1024))
        .datagram_send_buffer_size(4 * 1024)
        // Not CUBIC: video is app-limited between frames, and Quinn's CUBIC
        // cuts its window 30% on every loss and doesn't grow it back while
        // app-limited, so on Wi-Fi or Tailscale the window shrinks below a
        // frame's worth and paces each frame out over several milliseconds.
        // `pacer::Pacer` also reads `cwnd` as BBR's (about 2 x BDP).
        .congestion_controller_factory(Arc::new(desktop_bbr(traffic, tailnet)));
    if traffic == Traffic::Desktop {
        // Every video frame has its own stream (`framelink`). Send them in the
        // order they were written, not interleaved, so the oldest frame, which
        // the next one needs to decode, arrives first. A few hundred streams
        // cover frames still waiting to be read and cancelled ones.
        // A LAN hop ACKs a millisecond sooner than Tailscale. The frame is
        // shown when it arrives; the shorter delay only speeds loss detection.
        let mut ack = quinn::AckFrequencyConfig::default();
        let ack_delay = if tailnet { 2 } else { 1 };
        ack.ack_eliciting_threshold(quinn::VarInt::from_u32(1))
            .max_ack_delay(Some(Duration::from_millis(ack_delay)))
            .reordering_threshold(quinn::VarInt::from_u32(1));
        t.send_fairness(false)
            .max_concurrent_uni_streams(quinn::VarInt::from_u32(512))
            .ack_frequency_config(Some(ack));
    }
    if !tailnet {
        t.initial_rtt(LAN_INITIAL_RTT);
    }
    if tailnet {
        // Both files and desktop share the 1280-byte tunnel. Larger probes
        // cause WSAEMSGSIZE on Windows. Leave discovery enabled on the LAN.
        t.mtu_discovery_config(None);
    }
    Arc::new(t)
}

fn server_config_for(
    (cert, key): (Vec<u8>, Vec<u8>),
    tailnet: bool,
) -> Result<quinn::ServerConfig> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let cert = CertificateDer::from(cert);
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport(Traffic::Desktop, tailnet));
    // A LAN connection is tied to the address that redeemed its ticket.
    config.migration(false);
    Ok(config)
}

/// Builds a LAN-tuned server config (with PMTUD enabled for full Ethernet/Wi-Fi
/// frames) for accepting direct LAN connections on the shared host endpoint.
pub fn lan_server_config(identity: (Vec<u8>, Vec<u8>)) -> Result<Arc<quinn::ServerConfig>> {
    Ok(Arc::new(server_config_for(identity, false)?))
}

/// Listens on `listen` with the host's certificate and PKCS #8 private key.
/// Defaults to Tailscale-safe transport settings; direct LAN connections can
/// accept with [`lan_server_config`].
pub fn server(listen: SocketAddr, identity: (Vec<u8>, Vec<u8>)) -> Result<quinn::Endpoint> {
    let config = server_config_for(identity, true)?;
    udp_socket(listen, true)
        .and_then(|socket| endpoint(socket, Some(config)))
        .with_context(|| format!("could not listen on {listen}"))
}

fn endpoint(
    socket: std::net::UdpSocket,
    server: Option<quinn::ServerConfig>,
) -> std::io::Result<quinn::Endpoint> {
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        server,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
}

/// DSCP AF41 (interactive video) in the TOS byte: DSCP 34 shifted up by two
/// ECN bits. Wi-Fi WMM maps it to the video queue (RFC 8325).
const VIDEO_TOS: u32 = 34 << 2;

/// Binds a UDP socket with enlarged kernel send/receive buffers so high-bitrate
/// video frame bursts don't overflow the default OS receive buffer.
/// `interactive` marks desktop video for the Wi-Fi video queue. File
/// connections leave the mark off so a transfer doesn't sit in that queue.
/// The host's one listening socket carries both, and video is what it sends
/// while someone is connected, so that socket is marked.
fn udp_socket(bind: SocketAddr, interactive: bool) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    if bind.is_ipv6()
        && let Err(e) = socket.set_only_v6(false)
    {
        log::debug!("unable to make socket dual-stack: {e}");
    }
    for &size in UDP_SOCKET_BUFFER_CANDIDATES {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for &size in UDP_SOCKET_BUFFER_CANDIDATES {
        if socket.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    if interactive {
        mark_interactive_video(&socket);
    }
    socket.bind(&bind.into())?;
    Ok(socket.into())
}

/// Asks the network to queue this socket's packets with interactive video.
/// Failures are ignored: some systems refuse `IP_TOS`, and the socket still works.
fn mark_interactive_video(socket: &socket2::Socket) {
    if let Err(e) = socket.set_tos_v4(VIDEO_TOS) {
        log::debug!("could not set IP_TOS: {e}");
    }
    #[cfg(unix)]
    {
        let _ = set_ipv6_tclass(socket, VIDEO_TOS);
    }
    #[cfg(target_os = "linux")]
    {
        // mac80211 maps priority 4 to user priority 4, which is the video queue.
        let _ = set_socket_priority(socket, 4);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = set_video_service_type(socket);
    }
}

#[cfg(unix)]
fn set_ipv6_tclass(socket: &socket2::Socket, tclass: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let value = tclass as libc::c_int;
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_TCLASS,
            &value as *const _ as *const libc::c_void,
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn set_socket_priority(socket: &socket2::Socket, priority: i32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            &priority as *const _ as *const libc::c_void,
            std::mem::size_of_val(&priority) as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn set_video_service_type(socket: &socket2::Socket) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // `SO_NET_SERVICE_TYPE` / `NET_SERVICE_TYPE_VI` from `<sys/socket.h>`.
    const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
    const NET_SERVICE_TYPE_VI: libc::c_int = 3;
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_NET_SERVICE_TYPE,
            &NET_SERVICE_TYPE_VI as *const _ as *const libc::c_void,
            std::mem::size_of_val(&NET_SERVICE_TYPE_VI) as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// What `quinn::Endpoint::client` does, on a counted socket.
fn client_endpoint(bind: SocketAddr, interactive: bool) -> std::io::Result<quinn::Endpoint> {
    endpoint(udp_socket(bind, interactive)?, None)
}

/// A server with a throwaway certificate, for tests.
#[cfg(test)]
pub fn test_server(listen: SocketAddr) -> Result<(quinn::Endpoint, CertificateDer<'static>)> {
    let identity = crate::lan::saved::HostKeys::ephemeral().certificate();
    let cert = CertificateDer::from(identity.0.clone());
    Ok((server(listen, identity)?, cert))
}

pub fn client() -> Result<quinn::Endpoint> {
    client_for(Traffic::Desktop)
}

pub fn client_for(traffic: Traffic) -> Result<quinn::Endpoint> {
    let provider = provider();
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TailnetVerifier(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    let any6 = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0));
    let any4 = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0));
    let interactive = traffic == Traffic::Desktop;
    let endpoint =
        client_endpoint(any6, interactive).or_else(|_| client_endpoint(any4, interactive))?;
    configure_client(endpoint, tls, traffic, true)
}

pub fn lan_client(
    bind: SocketAddr,
    certificate: Vec<u8>,
    traffic: Traffic,
) -> Result<quinn::Endpoint> {
    crate::lan::check_certificate(&certificate)?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(certificate))?;
    let tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let endpoint = client_endpoint(bind, traffic == Traffic::Desktop)
        .with_context(|| format!("could not bind to LAN address {}", bind.ip()))?;
    configure_client(endpoint, tls, traffic, false)
}

fn configure_client(
    mut endpoint: quinn::Endpoint,
    mut tls: rustls::ClientConfig,
    traffic: Traffic,
    tailnet: bool,
) -> Result<quinn::Endpoint> {
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport(traffic, tailnet));
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

/// Accepts any certificate but still checks the handshake signature, so the
/// session keys belong to whoever holds the certificate's key.
#[derive(Debug)]
struct TailnetVerifier(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for TailnetVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn idle_timeout_outlasts_a_short_blackhole() {
        assert_eq!(KEEP_ALIVE, Duration::from_secs(2));
        assert_eq!(IDLE_TIMEOUT, Duration::from_secs(20));
        assert!(IDLE_TIMEOUT > KEEP_ALIVE * 4);
    }

    /// `host::handle` checks that a tailnet connection reached the host's
    /// Tailscale address, so a server on every address must see which one
    /// each connection was sent to.
    #[tokio::test]
    async fn server_sees_the_address_a_connection_reached() -> Result<()> {
        let identity = crate::lan::saved::HostKeys::ephemeral().certificate();
        let server = server(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), identity)?;
        let port = server.local_addr()?.port();
        let client = client()?;
        let _connect = client.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), CERT_NAME)?;
        let incoming = tokio::time::timeout(Duration::from_secs(3), server.accept())
            .await?
            .unwrap();
        let arrived = incoming.local_ip().map(|ip| ip.to_canonical());
        assert!(
            arrived.is_none_or(|ip| ip == Ipv4Addr::LOCALHOST),
            "{arrived:?}"
        );
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            assert!(arrived.is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn lan_requires_the_certificate_from_pairing() -> Result<()> {
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let identity = crate::lan::saved::HostKeys::ephemeral().certificate();
        let cert = identity.0.clone();
        let server = server(bind, identity)?;
        let addr = server.local_addr()?;
        let other = rcgen::generate_simple_self_signed(vec![CERT_NAME.to_string()])?;

        for (cert, accepted) in [(cert, true), (other.cert.der().to_vec(), false)] {
            let client = lan_client(bind, cert, Traffic::Desktop)?;
            let connect = client.connect(addr, CERT_NAME)?;
            let check =
                async { tokio::join!(connect, async { server.accept().await.unwrap().await }) };
            let (client_result, server_result) =
                tokio::time::timeout(Duration::from_secs(3), check).await?;
            assert_eq!(server_result.is_ok(), accepted, "{server_result:?}");
            assert_eq!(client_result.is_ok(), accepted, "{client_result:?}");
        }
        Ok(())
    }

    /// `host::listen` answers an unvalidated LAN source with a Retry. The
    /// viewer must then connect on its second attempt, which arrives
    /// validated.
    #[tokio::test]
    async fn lan_viewers_connect_after_a_retry() -> Result<()> {
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let identity = crate::lan::saved::HostKeys::ephemeral().certificate();
        let cert = identity.0.clone();
        let server = server(bind, identity)?;
        let addr = server.local_addr()?;
        let client = lan_client(bind, cert, Traffic::Desktop)?;
        let connect = client.connect(addr, CERT_NAME)?;
        let host = async {
            let first = server.accept().await.context("no first attempt")?;
            assert!(!first.remote_address_validated());
            assert!(first.may_retry());
            first.retry().map_err(|_| anyhow::anyhow!("retry failed"))?;
            let second = server.accept().await.context("no second attempt")?;
            assert!(second.remote_address_validated());
            anyhow::Ok(second.await?)
        };
        let (viewer, host) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(connect, host)
        })
        .await?;
        viewer?;
        host?;
        Ok(())
    }

    /// Forwards UDP to and from `host`, dropping the first `lost` datagrams
    /// a viewer sends.
    async fn lossy_path(host: SocketAddr, lost: usize) -> Result<SocketAddr> {
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let front = tokio::net::UdpSocket::bind(bind).await?;
        let back = tokio::net::UdpSocket::bind(bind).await?;
        back.connect(host).await?;
        let addr = front.local_addr()?;
        tokio::spawn(async move {
            let (mut up, mut down) = ([0; 2048], [0; 2048]);
            let mut viewer = None;
            let mut seen = 0;
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut up) => {
                        viewer = Some(from);
                        seen += 1;
                        if seen > lost {
                            let _ = back.send(&up[..n]).await;
                        }
                    }
                    Ok(n) = back.recv(&mut down) => {
                        if let Some(viewer) = viewer {
                            let _ = front.send_to(&down[..n], viewer).await;
                        }
                    }
                }
            }
        });
        Ok(addr)
    }

    /// `client::connect_lan` gives each address 2 s.
    #[tokio::test]
    async fn lan_dial_survives_losing_its_first_three_packets() -> Result<()> {
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let (server, cert) = test_server(bind)?;
        let path = lossy_path(server.local_addr()?, 3).await?;
        tokio::spawn(async move { server.accept().await.unwrap().await });
        let client = lan_client(bind, cert.to_vec(), Traffic::Desktop)?;
        tokio::time::timeout(Duration::from_secs(2), client.connect(path, CERT_NAME)?).await??;
        Ok(())
    }

    /// Datagrams `client` sends to a host that never answers within `wait`.
    async fn sent_to_a_silent_host(client: quinn::Endpoint, wait: Duration) -> Result<usize> {
        let silent = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        silent.set_nonblocking(true)?;
        let mut connecting = client.connect(silent.local_addr()?, CERT_NAME)?;
        assert!(tokio::time::timeout(wait, &mut connecting).await.is_err());
        // Counted before the attempt is dropped, which sends a close.
        let mut buf = [0; 2048];
        Ok(std::iter::from_fn(|| silent.recv(&mut buf).ok()).count())
    }

    #[tokio::test]
    async fn a_silent_lan_host_gets_only_a_few_packets() -> Result<()> {
        let cert = crate::lan::saved::HostKeys::ephemeral().certificate().0;
        let client = lan_client((Ipv4Addr::LOCALHOST, 0).into(), cert, Traffic::Files)?;
        let sent = sent_to_a_silent_host(client, Duration::from_secs(2)).await?;
        assert!((2..=9).contains(&sent), "{sent} datagrams");
        Ok(())
    }

    /// A relayed path can take hundreds of milliseconds to answer.
    #[tokio::test]
    async fn tailscale_dials_wait_before_resending() -> Result<()> {
        let sent = sent_to_a_silent_host(client()?, Duration::from_millis(500)).await?;
        assert_eq!(sent, 1);
        Ok(())
    }

    #[test]
    fn lan_video_starts_with_a_wider_burst_than_tailscale() {
        use quinn::congestion::ControllerFactory;
        let now = std::time::Instant::now();
        let lan = std::sync::Arc::new(desktop_bbr(Traffic::Desktop, false)).build(now, 1200);
        let wan = std::sync::Arc::new(desktop_bbr(Traffic::Desktop, true)).build(now, 1200);
        let files = std::sync::Arc::new(desktop_bbr(Traffic::Files, false)).build(now, 1200);
        assert!(lan.initial_window() >= LAN_VIDEO_BURST);
        assert!(lan.initial_window() > wan.initial_window());
        assert_eq!(files.initial_window(), wan.initial_window());
    }

    #[test]
    fn udp_socket_requests_large_kernel_buffers() -> Result<()> {
        let std_sock = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), true)?;
        let sock = socket2::SockRef::from(&std_sock);
        // Must be larger than a single 45 Mbit/s 60 fps frame (~96 KB) so LAN
        // bursts don't overflow the default OS receive buffer.
        assert!(
            sock.recv_buffer_size()? >= 256 * 1024,
            "recv buffer was {} bytes",
            sock.recv_buffer_size()?
        );
        assert!(
            sock.send_buffer_size()? >= 256 * 1024,
            "send buffer was {} bytes",
            sock.send_buffer_size()?
        );
        Ok(())
    }

    #[test]
    fn desktop_udp_is_marked_as_interactive_video() -> Result<()> {
        let std_sock = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), true)?;
        let sock = socket2::SockRef::from(&std_sock);
        match sock.tos_v4() {
            Ok(tos) => assert_eq!(tos, VIDEO_TOS, "desktop TOS {tos:#x}"),
            // Windows can refuse IP_TOS. The socket still binds.
            Err(e) if cfg!(windows) => log::debug!("IP_TOS unavailable: {e}"),
            Err(e) => return Err(e.into()),
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let mut priority: libc::c_int = 0;
            let mut len = std::mem::size_of_val(&priority) as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PRIORITY,
                    &mut priority as *mut _ as *mut libc::c_void,
                    &mut len,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(priority, 4, "Wi-Fi video queue priority");
        }
        Ok(())
    }

    #[test]
    fn file_udp_stays_best_effort() -> Result<()> {
        let std_sock = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), false)?;
        let sock = socket2::SockRef::from(&std_sock);
        if let Ok(tos) = sock.tos_v4() {
            assert_ne!(tos, VIDEO_TOS);
        }
        Ok(())
    }
}
