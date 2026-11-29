//! The phone web app.
//!
//! Phones and tablets can't host, and ORD has no app for them. They open this
//! page in Chrome instead, usually by scanning the pairing QR code in the
//! launcher. The host serves it over HTTPS on TCP, at the same port number and
//! Tailscale address as QUIC, with the certificate Tailscale issues for the
//! host's MagicDNS name. A real certificate is what makes the page a secure
//! context, which WebCodecs and the wake lock need.
//!
//! Access control matches the rest of the host: only Tailscale addresses that
//! `tailnet::authorize` accepts get past the TCP accept, before TLS. The
//! WebSocket also checks `Origin`, so another site open on the phone can't
//! drive the desktop through the phone's own Tailscale address.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self, Message};
use winit::keyboard::KeyCode;

use crate::host::{Action, AudioOut, Desktop, Shared, Startup};
use crate::profile::Profile;
use crate::proto::{Input, MouseButton};
use crate::videos::http::{Body, Request, Response};
use crate::{client, net, settings, tailnet};

/// How long to wait before asking Tailscale for a certificate again.
const RETRY: Duration = Duration::from_secs(300);
/// Tailscale renews its cached certificate when it is close to expiring.
const RENEW: Duration = Duration::from_secs(12 * 3600);
const HANDSHAKE: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 8 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const STALL: Duration = Duration::from_secs(30 * 60);
const MAX_TEXT: usize = 256;

const VIDEO: u8 = 1;
const AUDIO: u8 = 2;

const INDEX: &str = include_str!("../web/index.html");
const SCRIPT: &str = include_str!("../web/app.js");
const STYLE: &str = include_str!("../web/app.css");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
const ICON: &[u8] = include_bytes!("../chrome-extension/icons/128.png");

/// The page's address under `host`, a Tailscale IP or MagicDNS name.
pub fn url(host: &str, port: u16) -> String {
    if port == 443 {
        format!("https://{host}/")
    } else {
        format!("https://{host}:{port}/")
    }
}

/// Phone access as the host last reported it. The launcher shows it next to
/// the pairing QR code.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// The direct link, by Tailscale IP, which needs no DNS on the phone.
    pub url: String,
    pub ready: bool,
    pub problem: Option<String>,
    /// The MagicDNS link, once Tailscale has issued its certificate.
    #[serde(default)]
    pub named_url: Option<String>,
}

fn status_path() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("phone.json"))
}

fn write_status(status: &Status) {
    let Ok(path) = status_path() else { return };
    if let Err(e) = settings::atomic_write(&path, |file| {
        serde_json::to_writer_pretty(file, status)?;
        Ok(())
    }) {
        log::debug!("could not save phone access status: {e:#}");
    }
}

/// Called when the host stops, so the launcher doesn't show a stale link.
pub fn clear_status() {
    if let Ok(path) = status_path() {
        let _ = std::fs::remove_file(path);
    }
}

pub fn read_status() -> Option<Status> {
    serde_json::from_slice(&std::fs::read(status_path().ok()?).ok()?).ok()
}

type CertTask = JoinHandle<Result<Arc<CertifiedKey>>>;

/// Accepts phone connections over HTTPS on the Tailscale address.
///
/// The address in the pairing QR code is the Tailscale IP, so a phone needs
/// no DNS to find the page. Let's Encrypt can't certify a 100.x address, so
/// that address is served with a self-signed certificate the phone taps
/// through once. TLS authenticates nothing here anyway: only authorized
/// tailnet peers get past the TCP accept, and WireGuard already protects the
/// connection, as for desktop sessions (`net::TailnetVerifier`). When MagicDNS
/// works, the MagicDNS name is also served, with Tailscale's real certificate.
pub struct Listener {
    dns: String,
    listen: SocketAddr,
    open: Option<(TcpListener, TlsAcceptor, Arc<Certs>)>,
    /// Waits before opening again after a failure.
    retry: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Fetches, or later renews, the certificate for the MagicDNS name.
    named: Option<CertTask>,
}

impl Listener {
    pub fn new(dns: String, listen: SocketAddr) -> Self {
        let mut listener = Self {
            dns,
            listen,
            open: None,
            retry: None,
            named: None,
        };
        listener.try_open();
        listener
    }

    fn url(&self) -> String {
        url(&self.listen.ip().to_string(), self.listen.port())
    }

    fn report(&self, ready: bool, problem: Option<String>) {
        let named = self.open.as_ref().is_some_and(|(_, _, certs)| {
            certs
                .named
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        });
        write_status(&Status {
            url: self.url(),
            ready,
            problem,
            named_url: named.then(|| url(&self.dns, self.listen.port())),
        });
    }

    fn try_open(&mut self) {
        match self.bind() {
            Ok(open) => {
                log::info!("phone access ready at {}", self.url());
                self.open = Some(open);
                self.retry = None;
                self.report(true, None);
                if !self.dns.is_empty() {
                    self.named = Some(fetch(&self.dns, Duration::ZERO));
                }
            }
            Err(e) => {
                log::warn!("phone access unavailable: {e:#}");
                self.report(false, Some(format!("{e:#}")));
                self.retry = Some(Box::pin(tokio::time::sleep(RETRY)));
            }
        }
    }

    fn bind(&self) -> Result<(TcpListener, TlsAcceptor, Arc<Certs>)> {
        let certs = Arc::new(Certs {
            dns: self.dns.to_ascii_lowercase(),
            ip: ip_certificate(self.listen.ip())?,
            named: std::sync::RwLock::new(None),
        });
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(certs.clone());
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let socket = std::net::TcpListener::bind(self.listen)
            .with_context(|| format!("could not listen on TCP {}", self.listen))?;
        socket.set_nonblocking(true)?;
        Ok((
            TcpListener::from_std(socket)?,
            TlsAcceptor::from(Arc::new(config)),
            certs,
        ))
    }

    /// The next TCP connection, with the TLS settings to accept it with.
    /// Never returns while phone access is unavailable. Cancel-safe.
    pub async fn accept(&mut self) -> (TcpStream, SocketAddr, TlsAcceptor) {
        loop {
            let Some((tcp, tls, certs)) = &self.open else {
                match &mut self.retry {
                    Some(wait) => wait.await,
                    None => std::future::pending().await,
                }
                self.try_open();
                continue;
            };
            let named = async {
                match &mut self.named {
                    Some(task) => flatten(task.await),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                accepted = tcp.accept() => match accepted {
                    Ok((stream, peer)) => return (stream, peer, tls.clone()),
                    Err(e) => {
                        log::debug!("phone accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                },
                result = named => {
                    let next = match result {
                        Ok(key) => {
                            let first = certs
                                .named
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .replace(key)
                                .is_none();
                            if first {
                                log::info!(
                                    "phone access also at {}",
                                    url(&self.dns, self.listen.port())
                                );
                                self.report(true, None);
                            }
                            RENEW
                        }
                        Err(e) => {
                            log::info!("phone access is by IP address only: {e:#}");
                            RETRY
                        }
                    };
                    self.named = Some(fetch(&self.dns, next));
                }
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(task) = &self.named {
            task.abort();
        }
    }
}

/// Picks the certificate by the name the browser asked for. A browser opening
/// `https://100.x.y.z/` sends no name, and gets the self-signed one.
#[derive(Debug)]
struct Certs {
    dns: String,
    ip: Arc<CertifiedKey>,
    named: std::sync::RwLock<Option<Arc<CertifiedKey>>>,
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if !self.dns.is_empty() && hello.server_name() == Some(self.dns.as_str()) {
            let named = self.named.read().unwrap_or_else(|e| e.into_inner());
            if let Some(key) = named.as_ref() {
                return Some(key.clone());
            }
        }
        Some(self.ip.clone())
    }
}

fn flatten<T>(joined: Result<Result<T>, tokio::task::JoinError>) -> Result<T> {
    joined.context("certificate task failed")?
}

fn fetch(dns: &str, after: Duration) -> CertTask {
    let dns = dns.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        named_certificate(&dns).await
    })
}

fn certified_key(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<CertifiedKey>> {
    let signer = rustls::crypto::ring::sign::any_supported_type(&key)
        .context("unsupported certificate key")?;
    Ok(Arc::new(CertifiedKey::new(chain, signer)))
}

/// Tailscale's Let's Encrypt certificate for the MagicDNS name.
async fn named_certificate(dns: &str) -> Result<Arc<CertifiedKey>> {
    let dir = settings::data_dir()?.join("phone");
    private_dir(&dir)?;
    let (cert, key) = (dir.join("certificate.pem"), dir.join("key.pem"));
    tailnet::cert(dns, &cert, &key).await?;
    let chain = CertificateDer::pem_file_iter(&cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .context("could not read the Tailscale certificate")?;
    let key = PrivateKeyDer::from_pem_file(&key).context("could not read the certificate key")?;
    certified_key(chain, key).context("the Tailscale certificate is not usable")
}

/// How long a self-signed certificate lasts. Apple refuses TLS certificates
/// valid for more than 825 days.
const IP_CERT_DAYS: i64 = 397;

/// The self-signed certificate for the Tailscale address, saved in
/// `<data dir>/phone/` so a phone's exception for it survives host restarts.
/// A new one is made when the address changes or it is a month from expiring.
#[derive(Serialize, Deserialize)]
struct SavedCertificate {
    ip: IpAddr,
    /// Unix seconds.
    expires: i64,
    certificate: String,
    key: String,
}

fn ip_certificate(ip: IpAddr) -> Result<Arc<CertifiedKey>> {
    let dir = settings::data_dir()?.join("phone");
    private_dir(&dir)?;
    let path = dir.join("ip-certificate.json");
    let now = time::OffsetDateTime::now_utc();
    let saved = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SavedCertificate>(&bytes).ok())
        .filter(|saved| saved.ip == ip && saved.expires - now.unix_timestamp() > 30 * 24 * 3600);
    let saved = match saved {
        Some(saved) => saved,
        None => {
            let saved = new_ip_certificate(ip, now)?;
            settings::atomic_write(&path, |file| {
                serde_json::to_writer(file, &saved)?;
                Ok(())
            })?;
            saved
        }
    };
    let chain = vec![
        CertificateDer::from_pem_slice(saved.certificate.as_bytes())
            .context("invalid saved certificate")?,
    ];
    let key = PrivateKeyDer::from_pem_slice(saved.key.as_bytes())
        .context("invalid saved certificate key")?;
    certified_key(chain, key)
}

fn new_ip_certificate(ip: IpAddr, now: time::OffsetDateTime) -> Result<SavedCertificate> {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
    params.subject_alt_names = vec![rcgen::SanType::IpAddress(ip)];
    params.distinguished_name.push(
        rcgen::DnType::CommonName,
        format!("Open Remote Desktop {ip}"),
    );
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.not_before = now - time::Duration::days(1);
    let expires = now + time::Duration::days(IP_CERT_DAYS);
    params.not_after = expires;
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    Ok(SavedCertificate {
        ip,
        expires: expires.unix_timestamp(),
        certificate: cert.pem(),
        key: key.serialize_pem(),
    })
}

fn private_dir(dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// The addresses the page is served under: the Tailscale IP, and the
/// MagicDNS name when there is one.
struct Names {
    dns: String,
    ip: String,
    port: u16,
}

impl Names {
    /// The address a request's `Host` header names, if it is one of ours.
    fn site(&self, host: Option<&str>) -> Option<Site> {
        let host = host?.to_ascii_lowercase();
        let port = format!(":{}", self.port);
        let name = host.strip_suffix(&port).unwrap_or(&host);
        let ours =
            name == self.ip || (!self.dns.is_empty() && name == self.dns.to_ascii_lowercase());
        ours.then(|| Site {
            name: name.to_string(),
            port: self.port,
        })
    }

    /// For answers to requests that named no address of ours.
    fn fallback(&self) -> Site {
        Site {
            name: self.ip.clone(),
            port: self.port,
        }
    }
}

/// The address one request reached the page by.
struct Site {
    name: String,
    port: u16,
}

impl Site {
    fn origin(&self) -> String {
        url(&self.name, self.port).trim_end_matches('/').to_string()
    }

    /// Whether the page was opened by IP address rather than MagicDNS name.
    fn by_ip(&self) -> bool {
        self.name.parse::<IpAddr>().is_ok()
    }
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn path(&self) -> &str {
        self.target.split(['?', '#']).next().unwrap_or_default()
    }

    fn has_token(&self, name: &str, token: &str) -> bool {
        self.header(name).is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    }
}

/// Reads one request head, keeping whatever follows it in `buf` for the
/// body and later requests. `None` when the browser closed an idle connection.
async fn read_head(
    stream: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
) -> Result<Option<Head>> {
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        ensure!(buf.len() <= MAX_HEAD, "request head too large");
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            ensure!(buf.is_empty(), "connection closed mid-request");
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let text = std::str::from_utf8(&buf[..end]).context("request head is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let mut start = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version)) = (start.next(), start.next(), start.next())
    else {
        bail!("malformed request line");
    };
    ensure!(version == "HTTP/1.1", "unsupported HTTP version {version}");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let head = Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
    };
    buf.drain(..end + 4);
    Ok(Some(head))
}

/// Reads a `Content-Length` body of at most `MAX_BODY` bytes.
async fn read_body(
    stream: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    head: &Head,
) -> Result<Option<Vec<u8>>> {
    if head.header("transfer-encoding").is_some() {
        return Ok(None);
    }
    let len: usize = match head.header("content-length") {
        None => 0,
        Some(len) => len.parse().context("invalid Content-Length")?,
    };
    if len > MAX_BODY {
        return Ok(None);
    }
    let mut chunk = [0u8; 4096];
    while buf.len() < len {
        let n = stream.read(&mut chunk).await?;
        ensure!(n > 0, "connection closed mid-body");
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(Some(buf.drain(..len).collect()))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        301 => "Moved Permanently",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        421 => "Misdirected Request",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

async fn respond(
    stream: &mut (impl AsyncWrite + Unpin),
    site: &Site,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let code = status
        .split(' ')
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or(500);
    let response = Response::new(code, content_type, Body::Bytes(body.to_vec()))
        .with("Cache-Control", "no-cache");
    send(stream, site, response, false).await
}

/// Writes a response. A streamed body is sent chunked; `head_only` leaves
/// the body out, for `HEAD`.
async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    site: &Site,
    response: Response,
    head_only: bool,
) -> Result<()> {
    let origin = site.origin();
    let ws = origin.replacen("https://", "wss://", 1);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason(response.status)
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if response.header("content-length").is_none() {
        match &response.body {
            Body::Empty => head.push_str("Content-Length: 0\r\n"),
            Body::Bytes(bytes) => head.push_str(&format!("Content-Length: {}\r\n", bytes.len())),
            Body::File { len, .. } => head.push_str(&format!("Content-Length: {len}\r\n")),
            Body::Stream { .. } if head_only => {}
            Body::Stream { .. } => head.push_str("Transfer-Encoding: chunked\r\n"),
        }
    }
    head.push_str(&format!(
        "X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Permissions-Policy: camera=(), microphone=(), geolocation=()\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
         img-src 'self' data:; media-src 'self'; manifest-src 'self'; connect-src 'self' {ws}; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         \r\n"
    ));
    stream.write_all(head.as_bytes()).await?;
    if !head_only {
        match response.body {
            Body::Empty => {}
            Body::Bytes(bytes) => stream.write_all(&bytes).await?,
            Body::File { file, len } => {
                let mut file = file.take(len);
                let mut chunk = vec![0u8; 256 * 1024];
                let mut sent = 0;
                loop {
                    let n = file.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    write_stalled(stream, &chunk[..n]).await?;
                    sent += n as u64;
                }
                ensure!(sent == len, "the file got shorter while it was sent");
            }
            Body::Stream { mut reader, guard } => {
                let mut chunk = vec![0u8; 64 * 1024];
                loop {
                    let n = reader.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    let mut framed = format!("{n:x}\r\n").into_bytes();
                    framed.extend_from_slice(&chunk[..n]);
                    framed.extend_from_slice(b"\r\n");
                    write_stalled(stream, &framed).await?;
                }
                stream.write_all(b"0\r\n\r\n").await?;
                drop(guard);
            }
        }
    }
    stream.flush().await?;
    Ok(())
}

/// A paused video stops reading for a while, so only a very long stall
/// counts as a dead viewer.
async fn write_stalled(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    tokio::time::timeout(STALL, stream.write_all(bytes))
        .await
        .context("the viewer stopped reading")??;
    Ok(())
}

/// The decoded path and query of a request target.
fn split_target(target: &str) -> (String, Vec<(String, String)>) {
    let target = target.split('#').next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .into_owned();
    let query = form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    (path, query)
}

/// Serves one phone connection: static files, the device list, or a
/// WebSocket desktop session.
pub(crate) async fn handle(
    stream: TcpStream,
    peer: SocketAddr,
    tls: TlsAcceptor,
    shared: Arc<Shared>,
    slot: OwnedSemaphorePermit,
) -> Result<()> {
    let ip = peer.ip().to_canonical();
    ensure!(
        tailnet::is_tailnet_ip(ip),
        "refused {ip}: not a Tailscale address"
    );
    let device = match tailnet::authorize(ip, shared.owner).await {
        Ok(peer) => peer.device,
        Err(e) => bail!("refused {ip}: {e:#}"),
    };
    let _ = stream.set_nodelay(true);
    let mut stream = tokio::time::timeout(HANDSHAKE, tls.accept(stream))
        .await
        .context("TLS handshake timed out")??;
    let names = Names {
        dns: shared.dns.clone(),
        ip: shared.address.ip().to_string(),
        port: shared.address.port(),
    };
    let mut slot = Some(slot);
    let mut limit = HANDSHAKE;
    let mut buf = Vec::with_capacity(4096);
    loop {
        let Some(head) = tokio::time::timeout(limit, read_head(&mut stream, &mut buf))
            .await
            .context("request timed out")??
        else {
            return Ok(());
        };
        // An idle keep-alive connection doesn't hold a handshake slot.
        drop(slot.take());
        limit = IDLE;
        let Some(site) = names.site(head.header("host")) else {
            respond(
                &mut stream,
                &names.fallback(),
                "421 Misdirected Request",
                "text/plain",
                b"Wrong host",
            )
            .await?;
            return Ok(());
        };
        let (path, query) = split_target(&head.target);
        if path == "/videos" || path.starts_with("/videos/") {
            let Some(body) = tokio::time::timeout(IDLE, read_body(&mut stream, &mut buf, &head))
                .await
                .context("request body timed out")??
            else {
                let response = Response::error(413, "Request body is too large.");
                send(&mut stream, &site, response, false).await?;
                return Ok(());
            };
            if !matches!(
                head.method.as_str(),
                "GET" | "HEAD" | "POST" | "PUT" | "DELETE"
            ) {
                let response = Response::error(405, "Method not allowed.");
                send(&mut stream, &site, response, false).await?;
                return Ok(());
            }
            let head_only = head.method == "HEAD";
            let response = match &shared.videos {
                Some(videos) => {
                    videos
                        .handle(Request {
                            method: head.method,
                            path,
                            query,
                            headers: head.headers,
                            body,
                        })
                        .await
                }
                None => Response::error(503, "Videos could not open its library on this host."),
            };
            send(&mut stream, &site, response, head_only).await?;
            continue;
        }
        if head.method != "GET" {
            respond(
                &mut stream,
                &site,
                "405 Method Not Allowed",
                "text/plain",
                b"",
            )
            .await?;
            return Ok(());
        }
        let (content_type, body): (&str, &[u8]) = match head.path() {
            "/ws" => {
                return upgrade(stream, head, &site, &shared, device).await;
            }
            "/" | "/index.html" => ("text/html; charset=utf-8", INDEX.as_bytes()),
            "/app.js" => ("text/javascript; charset=utf-8", SCRIPT.as_bytes()),
            "/app.css" => ("text/css; charset=utf-8", STYLE.as_bytes()),
            "/manifest.webmanifest" => ("application/manifest+json", MANIFEST.as_bytes()),
            "/icon.png" => ("image/png", ICON),
            "/api/devices" => {
                let list = serde_json::to_vec(&devices(&shared, &site).await)?;
                respond(&mut stream, &site, "200 OK", "application/json", &list).await?;
                continue;
            }
            _ => {
                respond(
                    &mut stream,
                    &site,
                    "404 Not Found",
                    "text/plain",
                    b"Not found",
                )
                .await?;
                continue;
            }
        };
        respond(&mut stream, &site, "200 OK", content_type, body).await?;
    }
}

#[derive(Serialize)]
struct DeviceList {
    host: String,
    devices: Vec<DeviceEntry>,
}

#[derive(Serialize)]
struct DeviceEntry {
    name: String,
    url: String,
    os: String,
    /// `this`, `hosting`, `busy`, `not_hosting` or `offline`.
    state: &'static str,
}

/// This host and your other devices that could host. Phones and tablets are
/// left out, since they can't host. Links to the others use the same kind of
/// address this page was opened by, so a phone without MagicDNS can follow
/// them.
async fn devices(shared: &Shared, site: &Site) -> DeviceList {
    let port = shared.address.port();
    let mut devices = vec![DeviceEntry {
        name: shared.name.clone(),
        url: url(&site.name, port),
        os: std::env::consts::OS.to_string(),
        state: "this",
    }];
    let Ok(status) = tailnet::status().await else {
        return DeviceList {
            host: shared.name.clone(),
            devices,
        };
    };
    let endpoint = net::client().ok();
    let mut probes = Vec::new();
    for node in status.hosts() {
        let address = match node.ipv4() {
            Some(ip) if site.by_ip() => ip.to_string(),
            _ => node.dns().to_string(),
        };
        if address.is_empty() {
            continue;
        }
        let entry = DeviceEntry {
            name: node.short_name().to_string(),
            url: url(&address, port),
            os: node.os.clone(),
            state: "offline",
        };
        let target = node.ipv4().filter(|_| node.online);
        let endpoint = endpoint.clone();
        probes.push(tokio::spawn(async move {
            let (Some(ip), Some(endpoint)) = (target, endpoint) else {
                return entry;
            };
            let probe = client::probe(&endpoint, SocketAddr::new(ip, port));
            let state = match tokio::time::timeout(Duration::from_secs(2), probe).await {
                Ok(Ok(info)) if info.busy => "busy",
                Ok(Ok(_)) => "hosting",
                _ => "not_hosting",
            };
            DeviceEntry { state, ..entry }
        }));
    }
    let mut others = Vec::new();
    for probe in probes {
        if let Ok(entry) = probe.await {
            others.push(entry);
        }
    }
    let rank = |state: &str| match state {
        "hosting" => 0,
        "busy" => 1,
        "not_hosting" => 2,
        _ => 3,
    };
    others.sort_by(|a, b| {
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| a.name.cmp(&b.name))
    });
    devices.extend(others);
    DeviceList {
        host: shared.name.clone(),
        devices,
    }
}

async fn upgrade<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    head: Head,
    site: &Site,
    shared: &Shared,
    device: String,
) -> Result<()> {
    // Another page open on the phone could otherwise reach this socket
    // through the phone's own, authorized, Tailscale address.
    if head.header("origin") != Some(site.origin().as_str()) {
        respond(
            &mut stream,
            site,
            "403 Forbidden",
            "text/plain",
            b"Wrong origin",
        )
        .await?;
        bail!("refused a WebSocket from another origin");
    }
    let key = head.header("sec-websocket-key");
    let (true, true, Some(key)) = (
        head.has_token("upgrade", "websocket"),
        head.header("sec-websocket-version") == Some("13"),
        key,
    ) else {
        respond(
            &mut stream,
            site,
            "400 Bad Request",
            "text/plain",
            b"Expected a WebSocket",
        )
        .await?;
        return Ok(());
    };
    let accept = derive_accept_key(key.as_bytes());
    let reply = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(reply.as_bytes()).await?;
    stream.flush().await?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(64 * 1024))
        .max_frame_size(Some(64 * 1024));
    let ws = WebSocketStream::from_raw_socket(stream, Role::Server, Some(config)).await;
    session(ws, shared, device).await
}

/// What the phone sends, as JSON text messages.
#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Command {
    /// Pointer position as a fraction of the host screen.
    Move {
        x: f32,
        y: f32,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    /// Wheel notches. Positive `dy` scrolls down.
    Scroll {
        dx: i32,
        dy: i32,
    },
    /// A `KeyboardEvent.code`, such as `KeyA` or `ControlLeft`.
    Key {
        code: String,
        down: bool,
    },
    /// Text typed on the on-screen keyboard.
    Text {
        text: String,
    },
    /// Let go of every key and button, e.g. when the page is hidden.
    Release,
    Keyframe,
}

impl Command {
    fn action(self) -> Option<Action> {
        let input = match self {
            Command::Move { x, y } if x.is_finite() && y.is_finite() => Input::MouseAbs {
                x: x.clamp(0.0, 1.0),
                y: y.clamp(0.0, 1.0),
            },
            Command::Move { .. } | Command::Keyframe => return None,
            Command::Button { button, down } => Input::Button { button, down },
            Command::Scroll { dx, dy } => Input::Scroll {
                dx: dx.clamp(-20, 20),
                dy: dy.clamp(-20, 20),
            },
            Command::Key { code, down } => Input::Key {
                code: key_code(&code)?,
                down,
            },
            Command::Text { text } => {
                let text: String = text
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_TEXT)
                    .collect();
                return (!text.is_empty()).then_some(Action::Text(text));
            }
            Command::Release => Input::ReleaseAll,
        };
        Some(Action::Input(input))
    }
}

/// Maps a browser key code to winit's, which follows the same standard but
/// calls the Meta keys Super.
fn key_code(code: &str) -> Option<KeyCode> {
    let code = match code {
        "MetaLeft" | "OSLeft" => "SuperLeft",
        "MetaRight" | "OSRight" => "SuperRight",
        code => code,
    };
    serde_json::from_value(serde_json::Value::String(code.into())).ok()
}

fn packet(kind: u8, timestamp_us: u64, keyframe: bool, data: &[u8]) -> Message {
    let mut b = Vec::with_capacity(10 + data.len());
    b.push(kind);
    b.extend_from_slice(&timestamp_us.to_le_bytes());
    b.push(keyframe as u8);
    b.extend_from_slice(data);
    Message::Binary(b.into())
}

fn notice(kind: &str, message: &str) -> Message {
    Message::text(serde_json::json!({ "t": kind, "message": message }).to_string())
}

async fn refuse<W>(sink: &mut W, why: &str) -> Result<()>
where
    W: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    sink.send(notice("refused", why)).await?;
    let _ = sink.close().await;
    Ok(())
}

async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<S>,
    shared: &Shared,
    device: String,
) -> Result<()> {
    let (mut sink, mut stream) = ws.split();
    let Some(_busy) = shared.claim(&device) else {
        return refuse(&mut sink, "already in a session").await;
    };
    log::info!("{device} connected from the phone web app");
    let (audio_tx, mut audio_rx) = mpsc::channel::<(u64, Bytes)>(32);
    let audio: AudioOut = Box::new(move |ts, opus| {
        // A full queue means the phone is behind. Dropped audio is concealed.
        let _ = audio_tx.try_send((ts, Bytes::copy_from_slice(opus)));
    });
    let closed = closed(&mut stream);
    let mut desktop = match Desktop::start(shared, Profile::Phone, audio, closed).await {
        Startup::Ready(desktop) => *desktop,
        Startup::Refused(why) => return refuse(&mut sink, &why).await,
        Startup::Closed => return Ok(()),
    };
    let accepted = &desktop.accepted;
    let hello = serde_json::json!({
        "t": "accepted",
        "host": accepted.host.name,
        "width": accepted.width,
        "height": accepted.height,
        "fps": accepted.fps,
        "encoder": accepted.encoder,
        "audio": accepted.audio,
    });
    let result = async {
        sink.send(Message::text(hello.to_string())).await?;
        let Desktop {
            frames,
            gate,
            input,
            failures,
            ..
        } = &mut desktop;
        let writer = async {
            loop {
                let message = tokio::select! {
                    biased;
                    Some((ts, opus)) = audio_rx.recv() => packet(AUDIO, ts, false, &opus),
                    frame = frames.next() => match frame {
                        Some(f) => packet(VIDEO, f.timestamp_us, f.keyframe, &f.data),
                        None => break,
                    },
                };
                sink.send(message).await?;
            }
            anyhow::Ok(())
        };
        let reader = async {
            while let Some(message) = stream.next().await {
                let text = match message? {
                    Message::Text(text) => text,
                    Message::Close(_) => break,
                    _ => continue,
                };
                let command = match serde_json::from_str::<Command>(&text) {
                    Ok(command) => command,
                    Err(e) => {
                        log::debug!("ignored phone message: {e}");
                        continue;
                    }
                };
                if let Command::Keyframe = command {
                    gate.request();
                } else if let Some(action) = command.action()
                    && input.send(action).await.is_err()
                {
                    bail!("input injection stopped");
                }
            }
            anyhow::Ok(())
        };
        let result = tokio::select! {
            r = writer => r.context("sending video"),
            r = reader => r.context("receiving input"),
            e = failures.next() => Err(e),
        };
        if let Err(e) = &result {
            let _ = sink.send(notice("ended", &format!("{e:#}"))).await;
        }
        let _ = sink.close().await;
        result
    }
    .await;
    desktop.stop().await;
    match result {
        // The phone hanging up, locking or losing signal shows up as a socket error.
        Err(e) if e.chain().any(|c| c.is::<tungstenite::Error>()) => {
            log::debug!("phone session ended: {e:#}");
            Ok(())
        }
        result => result,
    }
}

/// Resolves when the phone closes the socket during startup.
async fn closed<R>(stream: &mut R)
where
    R: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    while let Some(Ok(message)) = stream.next().await {
        if let Message::Close(_) = message {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_key_codes() {
        assert_eq!(key_code("KeyA"), Some(KeyCode::KeyA));
        assert_eq!(key_code("Enter"), Some(KeyCode::Enter));
        assert_eq!(key_code("ControlLeft"), Some(KeyCode::ControlLeft));
        assert_eq!(key_code("MetaLeft"), Some(KeyCode::SuperLeft));
        assert_eq!(key_code("F12"), Some(KeyCode::F12));
        assert_eq!(key_code("NotAKey"), None);
    }

    #[test]
    fn commands() {
        let parse = |json: &str| serde_json::from_str::<Command>(json).unwrap().action();
        assert!(matches!(
            parse(r#"{"t":"move","x":2.0,"y":-1.0}"#),
            Some(Action::Input(Input::MouseAbs { x: 1.0, y: 0.0 }))
        ));
        assert!(matches!(
            parse(r#"{"t":"button","button":"Right","down":true}"#),
            Some(Action::Input(Input::Button {
                button: MouseButton::Right,
                down: true
            }))
        ));
        assert!(matches!(
            parse(r#"{"t":"scroll","dx":0,"dy":500}"#),
            Some(Action::Input(Input::Scroll { dx: 0, dy: 20 }))
        ));
        assert!(matches!(
            parse(r#"{"t":"text","text":"hi\u0007"}"#),
            Some(Action::Text(t)) if t == "hi"
        ));
        assert!(parse(r#"{"t":"text","text":"\n"}"#).is_none());
        assert!(parse(r#"{"t":"key","code":"Nope","down":true}"#).is_none());
        assert!(parse(r#"{"t":"keyframe"}"#).is_none());
        assert!(serde_json::from_str::<Command>(r#"{"t":"exec"}"#).is_err());
    }

    #[test]
    fn host_and_origin() {
        let names = Names {
            dns: "box.tail1.ts.net".into(),
            ip: "100.86.235.83".into(),
            port: 47820,
        };
        let origin = |host| names.site(Some(host)).map(|site| site.origin());
        assert_eq!(
            origin("box.tail1.ts.net:47820").as_deref(),
            Some("https://box.tail1.ts.net:47820")
        );
        assert_eq!(
            origin("BOX.tail1.ts.net").as_deref(),
            Some("https://box.tail1.ts.net:47820")
        );
        assert_eq!(
            origin("100.86.235.83:47820").as_deref(),
            Some("https://100.86.235.83:47820")
        );
        assert!(names.site(Some("100.86.235.83:47820")).unwrap().by_ip());
        assert!(!names.site(Some("box.tail1.ts.net")).unwrap().by_ip());
        assert!(origin("100.86.235.84:47820").is_none());
        assert!(origin("box.tail1.ts.net:443").is_none());
        assert!(origin("evil.example:47820").is_none());
        assert!(names.site(None).is_none());
        // Without MagicDNS, only the IP address.
        let names = Names {
            dns: String::new(),
            ..names
        };
        assert!(names.site(Some("100.86.235.83:47820")).is_some());
        assert!(names.site(Some(":47820")).is_none());
        assert_eq!(url("box.tail1.ts.net", 443), "https://box.tail1.ts.net/");
        assert_eq!(url("100.86.235.83", 47820), "https://100.86.235.83:47820/");
    }

    #[test]
    fn makes_ip_certificates() {
        let ip: IpAddr = "100.86.235.83".parse().unwrap();
        let now = time::OffsetDateTime::now_utc();
        let saved = new_ip_certificate(ip, now).unwrap();
        assert!(saved.expires - now.unix_timestamp() > 390 * 24 * 3600);
        let chain = vec![CertificateDer::from_pem_slice(saved.certificate.as_bytes()).unwrap()];
        let key = PrivateKeyDer::from_pem_slice(saved.key.as_bytes()).unwrap();
        certified_key(chain, key).unwrap();
    }

    #[tokio::test]
    async fn reads_request_heads() {
        let raw = b"GET /api/devices?x=1 HTTP/1.1\r\nHost: box:47820\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\n\r\n";
        let mut buf = Vec::new();
        let head = read_head(&mut &raw[..], &mut buf).await.unwrap().unwrap();
        assert_eq!(head.method, "GET");
        assert_eq!(head.path(), "/api/devices");
        assert_eq!(head.header("host"), Some("box:47820"));
        assert!(head.has_token("upgrade", "websocket"));
        assert!(head.has_token("connection", "upgrade"));
        assert!(buf.is_empty());
        assert!(
            read_head(&mut &b""[..], &mut Vec::new())
                .await
                .unwrap()
                .is_none()
        );
        let partial = b"GET / HTTP/1.1\r\n";
        assert!(read_head(&mut &partial[..], &mut Vec::new()).await.is_err());
        let huge = vec![b'a'; MAX_HEAD + 2048];
        assert!(read_head(&mut &huge[..], &mut Vec::new()).await.is_err());
    }

    #[tokio::test]
    async fn reads_bodies_that_arrive_with_the_head() {
        let raw = b"PUT /videos/api/settings HTTP/1.1\r\nContent-Length: 7\r\n\r\n{\"a\":1}GET / HTTP/1.1\r\n\r\n";
        let mut stream = &raw[..];
        let mut buf = Vec::new();
        let head = read_head(&mut stream, &mut buf).await.unwrap().unwrap();
        let body = read_body(&mut stream, &mut buf, &head).await.unwrap();
        assert_eq!(body.as_deref(), Some(&b"{\"a\":1}"[..]));
        // The next request on the connection is still there.
        let next = read_head(&mut stream, &mut buf).await.unwrap().unwrap();
        assert_eq!((next.method.as_str(), next.path()), ("GET", "/"));

        let chunked = b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut stream = &chunked[..];
        let head = read_head(&mut stream, &mut buf).await.unwrap().unwrap();
        assert!(
            read_body(&mut stream, &mut buf, &head)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn decodes_targets() {
        let (path, query) = split_target("/videos/api/search?q=the+bear%21&x=%2F#frag");
        assert_eq!(path, "/videos/api/search");
        assert_eq!(
            query,
            [("q".into(), "the bear!".into()), ("x".into(), "/".into())]
        );
        assert_eq!(split_target("/videos/a%20b").0, "/videos/a b");
    }

    #[tokio::test]
    async fn streams_chunked_bodies() {
        let site = Site {
            name: "box.ts.net".into(),
            port: 47820,
        };
        let response = Response::new(
            200,
            "video/mp4",
            Body::Stream {
                reader: Box::pin(&b"hello"[..]),
                guard: Box::new(()),
            },
        );
        let mut out = Vec::new();
        send(&mut out, &site, response, false).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains("Transfer-Encoding: chunked\r\n"), "{text}");
        assert!(text.contains("media-src 'self'"), "{text}");
        assert!(text.ends_with("\r\n\r\n5\r\nhello\r\n0\r\n\r\n"), "{text}");
    }
}
