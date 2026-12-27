//! Talks to the local Tailscale service through its command-line tool.
//!
//! Tailscale is the security boundary: WireGuard authenticates every packet's
//! source address, so asking Tailscale "who owns this address?" tells the host
//! exactly which user and device is connecting.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer};
use tokio::sync::watch;

/// Deserializes a JSON `null` as `T::default()` so fields like `TailscaleIPs: null`
/// or `Health: null` while Tailscale is starting or stopped still parse cleanly.
fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Node {
    #[serde(default)]
    pub host_name: String,
    #[serde(rename = "ID", default)]
    pub id: String,
    #[serde(rename = "DNSName", default)]
    pub dns_name: String,
    #[serde(rename = "OS", default)]
    pub os: String,
    #[serde(rename = "UserID", default)]
    pub user_id: u64,
    #[serde(rename = "TailscaleIPs", default, deserialize_with = "null_as_default")]
    pub tailscale_ips: Vec<IpAddr>,
    #[serde(default)]
    pub online: bool,
    /// Name of the Tailscale relay (DERP) region used when no direct path exists.
    #[serde(default)]
    pub relay: String,
    /// The direct address in use. Empty when traffic goes through a relay.
    #[serde(default)]
    pub cur_addr: String,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// When the device was last connected to the tailnet, in RFC 3339.
    /// Tailscale reports `0001-01-01T00:00:00Z` for online devices.
    #[serde(default)]
    pub last_seen: String,
    /// True for this computer's own entry.
    #[serde(skip)]
    pub is_self: bool,
}

impl Node {
    /// When the device was last on the tailnet, in Unix seconds, if
    /// Tailscale knows.
    pub fn last_seen(&self) -> Option<i64> {
        use time::format_description::well_known::Rfc3339;
        let at = time::OffsetDateTime::parse(&self.last_seen, &Rfc3339).ok()?;
        (at.year() > 1).then(|| at.unix_timestamp())
    }

    /// The short device name from MagicDNS, e.g. `room-pc`.
    pub fn short_name(&self) -> &str {
        let name = self.dns_name.split('.').next().unwrap_or_default();
        if name.is_empty() {
            &self.host_name
        } else {
            name
        }
    }

    pub fn ipv4(&self) -> Option<IpAddr> {
        self.tailscale_ips.iter().copied().find(IpAddr::is_ipv4)
    }

    /// Whether this device can appear in the computer list.
    pub fn can_host(&self) -> bool {
        !["android", "ios", "ipados", "tvos"]
            .iter()
            .any(|os| self.os.eq_ignore_ascii_case(os))
    }

    /// The MagicDNS name without the trailing dot, e.g. `room-pc.tail1234.ts.net`.
    pub fn dns(&self) -> &str {
        self.dns_name.trim_end_matches('.')
    }

    pub fn matches_name(&self, query: &str) -> bool {
        let query = query.trim_end_matches('.');
        self.short_name().eq_ignore_ascii_case(query)
            || self.dns().eq_ignore_ascii_case(query)
            || self.host_name.eq_ignore_ascii_case(query)
    }

    pub fn path(&self) -> Path {
        if !self.cur_addr.is_empty() {
            Path::Direct(self.cur_addr.clone())
        } else if !self.relay.is_empty() {
            Path::Relay(self.relay.clone())
        } else {
            Path::Unknown
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    Direct(String),
    Relay(String),
    Unknown,
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Path::Direct(_) => write!(f, "direct"),
            Path::Relay(region) => write!(f, "relay ({region})"),
            Path::Unknown => write!(f, "no path yet"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Status {
    #[serde(default)]
    pub backend_state: String,
    #[serde(rename = "Self")]
    pub self_node: Node,
    #[serde(default)]
    pub peer: Option<HashMap<String, Node>>,
}

impl Status {
    pub fn peers(&self) -> impl Iterator<Item = &Node> {
        self.peer.iter().flat_map(|peers| peers.values())
    }

    pub fn owned_peers(&self) -> impl Iterator<Item = &Node> {
        self.peers().filter(|p| self.owns(p))
    }

    /// Whether `node` is an untagged device signed in as this computer's
    /// user, the only kind of device Computer Link talks to over Tailscale.
    pub fn owns(&self, node: &Node) -> bool {
        self.self_node.user_id != 0
            && node.user_id == self.self_node.user_id
            && node.tags.as_ref().is_none_or(|t| t.is_empty())
    }

    /// Your own devices that could host Computer Link: no phones or tablets.
    pub fn hosts(&self) -> impl Iterator<Item = &Node> {
        self.owned_peers().filter(|p| p.can_host())
    }

    /// Finds a peer by tailnet address, MagicDNS name or host name.
    pub fn find(&self, query: &str) -> Option<&Node> {
        let query = query.trim_end_matches('.').to_ascii_lowercase();
        self.peers()
            .chain(std::iter::once(&self.self_node))
            .find(|n| {
                n.tailscale_ips.iter().any(|ip| ip.to_string() == query) || n.matches_name(&query)
            })
    }

    pub fn by_ip(&self, ip: IpAddr) -> Option<&Node> {
        self.peers()
            .chain(std::iter::once(&self.self_node))
            .find(|n| n.tailscale_ips.contains(&ip))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIs {
    node: WhoIsNode,
    user_profile: UserProfile,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIsNode {
    #[serde(rename = "StableID", default)]
    stable_id: String,
    #[serde(default)]
    computed_name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserProfile {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(default)]
    login_name: String,
}

/// A connecting device that Tailscale says belongs to the host's own user.
#[derive(Debug, Clone)]
pub struct Peer {
    pub device: String,
    /// The device's stable Tailscale node ID, the `ID` in `tailscale status`.
    pub node: String,
    pub login: String,
}

pub fn tailscale_bin() -> PathBuf {
    // Agent evals (`evals/`) answer from a made-up tailnet.
    #[cfg(feature = "agent-eval")]
    if let Some(exe) = std::env::var_os("CL_EVAL_TAILSCALE") {
        return exe.into();
    }
    #[cfg(target_os = "linux")]
    for path in [
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/snap/bin/tailscale",
    ] {
        if std::path::Path::new(path).is_file() {
            return path.into();
        }
    }
    #[cfg(target_os = "macos")]
    {
        for path in [
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            "/opt/homebrew/bin/tailscale",
            "/usr/local/bin/tailscale",
        ] {
            if std::path::Path::new(path).is_file() {
                return path.into();
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let user_app =
                PathBuf::from(home).join("Applications/Tailscale.app/Contents/MacOS/Tailscale");
            if user_app.is_file() {
                return user_app;
            }
        }
    }
    #[cfg(windows)]
    {
        for root in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(root) {
                let exe = PathBuf::from(root).join("Tailscale/tailscale.exe");
                if exe.is_absolute() && exe.is_file() {
                    return exe;
                }
            }
        }
        "tailscale.exe".into()
    }
    #[cfg(not(windows))]
    "tailscale".into()
}

/// Preferences returned by `tailscale debug prefs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Prefs {
    #[serde(default)]
    pub want_running: bool,
    #[serde(default)]
    pub logged_out: bool,
    #[serde(default)]
    pub shields_up: bool,
    #[serde(rename = "CorpDNS", default)]
    pub corp_dns: bool,
    #[serde(default)]
    pub route_all: bool,
    #[serde(rename = "ExitNodeID", default)]
    pub exit_node_id: String,
    #[serde(rename = "ExitNodeIP", default)]
    pub exit_node_ip: String,
    #[serde(rename = "ExitNodeAllowLANAccess", default)]
    pub exit_node_allow_lan_access: bool,
    #[serde(default)]
    pub operator_user: String,
    #[serde(default)]
    pub config: Option<PrefsConfig>,
}

impl Prefs {
    /// The configured exit node IP or ID, if one is active.
    pub fn exit_node(&self) -> Option<&str> {
        if !self.exit_node_ip.is_empty() {
            Some(&self.exit_node_ip)
        } else if !self.exit_node_id.is_empty() {
            Some(&self.exit_node_id)
        } else {
            None
        }
    }

    /// The Tailscale account's login or display name, if recorded.
    pub fn account(&self) -> Option<&str> {
        let user = self.config.as_ref()?.user_profile.as_ref()?;
        if !user.login_name.is_empty() {
            Some(&user.login_name)
        } else if !user.display_name.is_empty() {
            Some(&user.display_name)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PrefsConfig {
    #[serde(default)]
    pub user_profile: Option<PrefsUser>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PrefsUser {
    #[serde(default)]
    pub login_name: String,
    #[serde(default)]
    pub display_name: String,
}

/// Tailscale's current status and preferences, even when stopped or signed out.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub backend_state: String,
    pub self_node: Node,
    pub auth_url: String,
    pub health: Vec<String>,
    pub prefs: Option<Prefs>,
}

impl Snapshot {
    pub fn running(&self) -> bool {
        self.backend_state == "Running"
    }

    pub fn needs_login(&self) -> bool {
        self.backend_state == "NeedsLogin"
    }

    pub fn shields_up(&self) -> bool {
        self.prefs.as_ref().is_some_and(|p| p.shields_up)
    }

    /// Whether Tailscale currently blocks Computer Link from connecting or hosting.
    pub fn needs_computer_link_setup(&self) -> bool {
        !self.running() || self.shields_up()
    }
}

/// Serializes `tailscale` CLI invocations across threads and Computer Link
/// processes on macOS. Standalone Tailscale on macOS uses a single NEVPN IPC
/// channel and rejects concurrent CLI calls with `IPC is already established`.
/// On Linux and Windows the CLI talks to `tailscaled`'s LocalAPI, which serves
/// concurrent calls, so calls there don't wait for each other (the host's
/// per-connection `whois` would otherwise queue behind `status` and other
/// connections).
#[cfg(target_os = "macos")]
static CLI_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(target_os = "macos")]
pub(crate) struct CliGuard {
    _file: Option<std::fs::File>,
    _mem: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(target_os = "macos")]
pub(crate) async fn lock_cli() -> CliGuard {
    let mem = CLI_LOCK.lock().await;
    let file = tokio::task::spawn_blocking(lock_cli_file)
        .await
        .ok()
        .flatten();
    CliGuard {
        _file: file,
        _mem: mem,
    }
}

#[cfg(target_os = "macos")]
fn cli_lock_path() -> PathBuf {
    if let Ok(dir) = crate::settings::data_dir() {
        let run = dir.join("run");
        if std::fs::create_dir_all(&run).is_ok() {
            return run.join("tailscale-cli.lock");
        }
    }
    std::env::temp_dir().join("computer-link-tailscale-cli.lock")
}

#[cfg(target_os = "macos")]
fn lock_cli_file() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let path = cli_lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .ok()?;
    // SAFETY: `file` holds a valid open descriptor for the duration of the flock.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc == 0 { Some(file) } else { None }
}

/// Runs the Tailscale CLI with `args`, under [`CLI_LOCK`] on macOS, returning
/// stdout on success.
pub async fn run_cli(args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let call = crate::tailscale_log::Call::begin(args);
    #[cfg(target_os = "macos")]
    let guard = lock_cli().await;
    let call = call.started();
    let result = run_locked(args, timeout).await;
    #[cfg(target_os = "macos")]
    drop(guard);
    call.finish(&result);
    result
}

async fn run_locked(args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    run_command(&tailscale_bin(), args, timeout).await
}

async fn run_command(
    program: &std::path::Path,
    args: &[&str],
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    // Standalone Tailscale.app on macOS tries to launch its GUI app and exits 0
    // with non-JSON text when invoked without TERM/SHLVL (such as from a
    // LaunchAgent or Finder launch) unless TAILSCALE_BE_CLI=1 is set.
    #[cfg(target_os = "macos")]
    command.env("TAILSCALE_BE_CLI", "1");
    let child = command.args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(timeout, child)
        .await
        .context("Tailscale did not respond")?
        .context("could not run Tailscale. Make sure Tailscale is installed on this computer")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("tailscale {}: {detail}", args.join(" "));
    }
    Ok(out.stdout)
}

async fn run_bounded(args: &[&str]) -> Result<Vec<u8>> {
    run_cli(args, Duration::from_secs(3)).await
}

/// Reads local Tailscale preferences (`tailscale debug prefs`).
pub async fn prefs() -> Result<Prefs> {
    let raw = run_bounded(&["debug", "prefs"]).await?;
    let parsed = parse_prefs(&raw)?;
    write_cached_prefs(&parsed, &raw);
    Ok(parsed)
}

/// Like [`prefs`], but reuses a recent in-memory or on-disk answer up to
/// `max_age` old so periodic refreshes don't spawn `tailscale debug prefs`
/// every few seconds.
pub async fn prefs_cached(max_age: Duration) -> Result<Prefs> {
    if let Some(cached) = read_cached_prefs_memory(max_age) {
        return Ok(cached);
    }
    if let Some((cached, age)) = read_cached_prefs_disk(max_age) {
        write_cached_prefs_memory_at(&cached, age);
        return Ok(cached);
    }
    prefs().await
}

fn parse_prefs(raw: &[u8]) -> Result<Prefs> {
    serde_json::from_slice(raw).context("unexpected `tailscale debug prefs` output")
}

/// Reads Tailscale status and preferences regardless of whether it is running.
pub async fn snapshot() -> Result<Snapshot> {
    let (raw, prefs) = tokio::join!(run_bounded(&["status", "--json", "--peers=false"]), prefs());
    let mut snap = parse_snapshot(&raw?)?;
    snap.prefs = prefs.ok();
    Ok(snap)
}

fn parse_snapshot(raw: &[u8]) -> Result<Snapshot> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct RawSnapshot {
        #[serde(default)]
        backend_state: String,
        #[serde(rename = "Self", default)]
        self_node: Node,
        #[serde(rename = "AuthURL", default)]
        auth_url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        health: Vec<String>,
    }
    let mut parsed: RawSnapshot =
        serde_json::from_slice(raw).context("unexpected `tailscale status` output")?;
    parsed.self_node.is_self = true;
    Ok(Snapshot {
        backend_state: parsed.backend_state,
        self_node: parsed.self_node,
        auth_url: parsed.auth_url,
        health: parsed.health,
        prefs: None,
    })
}

/// Whether a failed Tailscale CLI error indicates root/operator permission is
/// required (used on Linux to prompt with `sudo` or suggest `--operator`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn needs_elevation(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "access denied",
        "requires root",
        "must be run as root",
        "permission denied",
        "--operator",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Extracts the first `https://` URL from Tailscale CLI output (for login prompts).
pub fn extract_url(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|token| {
        let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | '(' | ')'));
        trimmed
            .starts_with("https://")
            .then(|| trimmed.trim_end_matches(['.', ',', ';']).to_owned())
    })
}

const STATUS_CACHE_TTL: Duration = Duration::from_secs(5);
const STATUS_CACHE_FILE: &str = "tailscale-status-cache.json";
const LOCAL_CACHE_FILE: &str = "tailscale-local-cache.json";
const PREFS_CACHE_FILE: &str = "tailscale-prefs-cache.json";
static STATUS_CACHE: std::sync::OnceLock<Mutex<Option<(Instant, Status)>>> =
    std::sync::OnceLock::new();
static LOCAL_CACHE: std::sync::OnceLock<Mutex<Option<(Instant, Node)>>> =
    std::sync::OnceLock::new();
static PREFS_CACHE: std::sync::OnceLock<Mutex<Option<(Instant, Prefs)>>> =
    std::sync::OnceLock::new();

fn tailnet_cache_disabled() -> bool {
    std::env::var_os("CL_NO_TAILNET_CACHE").is_some()
}

fn read_cached_status_memory(max_age: Duration) -> Option<Status> {
    if tailnet_cache_disabled() {
        return None;
    }
    let cache = STATUS_CACHE.get_or_init(|| Mutex::new(None));
    let guard = cache.lock().ok()?;
    let (at, status) = guard.as_ref()?;
    (at.elapsed() < max_age).then(|| status.clone())
}

fn write_cached_status_memory_at(status: &Status, age: Duration) {
    if tailnet_cache_disabled() {
        return;
    }
    let cache = STATUS_CACHE.get_or_init(|| Mutex::new(None));
    let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((at, status.clone()));
    }
}

fn read_cached_local_memory(max_age: Duration) -> Option<Node> {
    if tailnet_cache_disabled() {
        return None;
    }
    let cache = LOCAL_CACHE.get_or_init(|| Mutex::new(None));
    let guard = cache.lock().ok()?;
    let (at, node) = guard.as_ref()?;
    (at.elapsed() < max_age).then(|| node.clone())
}

fn write_cached_local_memory_at(node: &Node, age: Duration) {
    if tailnet_cache_disabled() {
        return;
    }
    let cache = LOCAL_CACHE.get_or_init(|| Mutex::new(None));
    let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((at, node.clone()));
    }
}

fn read_cached_prefs_memory(max_age: Duration) -> Option<Prefs> {
    if tailnet_cache_disabled() {
        return None;
    }
    let cache = PREFS_CACHE.get_or_init(|| Mutex::new(None));
    let guard = cache.lock().ok()?;
    let (at, prefs) = guard.as_ref()?;
    (at.elapsed() < max_age).then(|| prefs.clone())
}

fn write_cached_prefs_memory_at(prefs: &Prefs, age: Duration) {
    if tailnet_cache_disabled() {
        return;
    }
    let cache = PREFS_CACHE.get_or_init(|| Mutex::new(None));
    let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((at, prefs.clone()));
    }
}

fn cache_file_path(file: &str) -> Option<PathBuf> {
    crate::settings::data_dir().ok().map(|d| d.join(file))
}

fn read_cache_file(file: &str, max_age: Duration) -> Option<(Vec<u8>, Duration)> {
    if tailnet_cache_disabled() {
        return None;
    }
    let path = cache_file_path(file)?;
    let meta = std::fs::metadata(&path).ok()?;
    let age = meta.modified().ok()?.elapsed().ok()?;
    if age >= max_age {
        return None;
    }
    let raw = std::fs::read(&path).ok()?;
    Some((raw, age))
}

fn write_cache_file(file: &str, raw: &[u8]) {
    if tailnet_cache_disabled() {
        return;
    }
    let Some(path) = cache_file_path(file) else {
        return;
    };
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, raw).is_ok() {
        let _ = crate::settings::ensure_private_file(&tmp);
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn read_cached_status_disk(max_age: Duration) -> Option<(Status, Duration)> {
    let (raw, age) = read_cache_file(STATUS_CACHE_FILE, max_age)?;
    Some((parse_status(&raw).ok()?, age))
}

fn read_cached_local_disk(max_age: Duration) -> Option<(Node, Duration)> {
    let (raw, age) = read_cache_file(LOCAL_CACHE_FILE, max_age)?;
    Some((parse_status(&raw).ok()?.self_node, age))
}

fn read_cached_prefs_disk(max_age: Duration) -> Option<(Prefs, Duration)> {
    let (raw, age) = read_cache_file(PREFS_CACHE_FILE, max_age)?;
    Some((parse_prefs(&raw).ok()?, age))
}

fn write_cached_prefs(prefs: &Prefs, raw: &[u8]) {
    write_cached_prefs_memory_at(prefs, Duration::ZERO);
    write_cache_file(PREFS_CACHE_FILE, raw);
}

pub async fn status() -> Result<Status> {
    status_cached(STATUS_CACHE_TTL).await
}

/// Like [`status`], accepting a cached in-memory or cross-process on-disk
/// answer up to `max_age` old so background daemons share one CLI call.
pub async fn status_cached(max_age: Duration) -> Result<Status> {
    if let Some(cached) = read_cached_status_memory(max_age) {
        return Ok(cached);
    }
    if let Some((cached, age)) = read_cached_status_disk(max_age) {
        write_cached_status_memory_at(&cached, age);
        return Ok(cached);
    }
    let raw = run_bounded(&["status", "--json"]).await?;
    let parsed = parse_status(&raw)?;
    write_cached_status_memory_at(&parsed, Duration::ZERO);
    write_cached_local_memory_at(&parsed.self_node, Duration::ZERO);
    write_cache_file(STATUS_CACHE_FILE, &raw);
    Ok(parsed)
}

pub async fn local_status() -> Result<Node> {
    local_status_cached(STATUS_CACHE_TTL).await
}

/// Like [`local_status`], reusing a cached full status or local-only status
/// from memory or disk up to `max_age` old across Computer Link processes.
pub async fn local_status_cached(max_age: Duration) -> Result<Node> {
    if let Some(cached) = read_cached_status_memory(max_age) {
        return Ok(cached.self_node);
    }
    if let Some((cached, age)) = read_cached_status_disk(max_age) {
        write_cached_status_memory_at(&cached, age);
        return Ok(cached.self_node);
    }
    if let Some(cached) = read_cached_local_memory(max_age) {
        return Ok(cached);
    }
    if let Some((cached, age)) = read_cached_local_disk(max_age) {
        write_cached_local_memory_at(&cached, age);
        return Ok(cached);
    }
    let raw = run_bounded(&["status", "--json", "--peers=false"]).await?;
    let status = parse_status(&raw)?;
    write_cached_local_memory_at(&status.self_node, Duration::ZERO);
    write_cache_file(LOCAL_CACHE_FILE, &raw);
    Ok(status.self_node)
}

fn parse_status(raw: &[u8]) -> Result<Status> {
    let mut status: Status =
        serde_json::from_slice(raw).context("unexpected `tailscale status` output")?;
    status.self_node.is_self = true;
    if status.backend_state != "Running" {
        match status.backend_state.as_str() {
            "NeedsLogin" => bail!("You're not signed in to Tailscale"),
            "NeedsMachineAuth" => {
                bail!("This computer needs approval in your Tailscale admin console")
            }
            "Stopped" => bail!("Tailscale is disconnected"),
            "Starting" => bail!("Tailscale is starting…"),
            "NoState" => bail!("Tailscale isn't running"),
            other => bail!("Tailscale is not connected ({other})"),
        }
    }
    Ok(status)
}

/// Accepts `ip` only if Tailscale says it belongs to an untagged device signed
/// in as `owner`. Any lookup failure refuses the connection.
pub async fn authorize(ip: IpAddr, owner: u64) -> Result<Peer> {
    let raw = run_bounded(&["whois", "--json", &ip.to_string()]).await?;
    let who: WhoIs = serde_json::from_slice(&raw).context("unexpected `tailscale whois` output")?;
    if who.node.tags.as_ref().is_some_and(|t| !t.is_empty()) {
        bail!(
            "{} is a tagged device, not one of your own",
            who.node.computed_name
        );
    }
    if who.user_profile.id != owner {
        bail!(
            "{} belongs to {}, not to this computer's Tailscale user",
            who.node.computed_name,
            who.user_profile.login_name
        );
    }
    Ok(Peer {
        // Strip controls so a hostile whois payload cannot inject newlines
        // into host.log lines that print the device or login.
        device: sanitize_label(&who.node.computed_name),
        node: sanitize_label(&who.node.stable_id),
        login: sanitize_label(&who.user_profile.login_name),
    })
}

/// Strips ASCII control characters so values from Tailscale or saved LAN
/// pairings cannot inject newlines into host.log.
pub(crate) fn sanitize_label(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Recent successful [`authorize`] answers by source address, so a device
/// that opens several connections in a row (probe, preview, load, session)
/// costs one `tailscale whois`. Connections that arrive while a lookup for
/// the same address and owner is still running wait for its answer instead
/// of starting their own. Failures are never kept: a failed, timed-out or
/// cancelled lookup refuses everyone waiting on it, and the next connection
/// looks up again. The host clears it whenever its own identity changes and
/// after each pass that revokes saved LAN keys. A lookup running across a
/// clear is detached: its answer isn't kept or given to later callers.
#[derive(Default)]
pub struct Authorized {
    state: Mutex<AuthorizedState>,
}

#[derive(Default)]
struct AuthorizedState {
    /// Raised by every [`Authorized::clear`].
    generation: u64,
    entries: HashMap<IpAddr, Remembered>,
    /// Lookups still running, by source address and owner.
    lookups: HashMap<(IpAddr, u64), Lookup>,
    /// Numbers lookups, so a finished one only removes its own entry.
    next_lookup: u64,
}

struct Remembered {
    owner: u64,
    peer: Peer,
    at: Instant,
}

/// What a shared lookup hands its waiters. `None` until it finishes.
type Answer = Option<std::result::Result<Peer, String>>;

struct Lookup {
    id: u64,
    answer: watch::Receiver<Answer>,
}

/// How a caller of [`Authorized::authorize_with`] gets its answer.
enum Start<'a> {
    Remembered(Peer),
    Wait(watch::Receiver<Answer>),
    Lead(Leading<'a>),
}

/// The caller running a shared lookup. Dropping it ends the lookup: it
/// removes the lookup from the cache, keeps the answer [`Leading::finish`]
/// gave it if that answer is a success, and hands that answer to everyone
/// waiting. When the caller is dropped mid-lookup (it was cancelled or timed
/// out), no answer was given, so its watch sender is dropped without one,
/// which refuses the waiters.
struct Leading<'a> {
    cache: &'a Authorized,
    key: (IpAddr, u64),
    id: u64,
    /// The cache's generation when the lookup started.
    generation: u64,
    answer: watch::Sender<Answer>,
    /// The lookup's answer and when it arrived, once it has.
    outcome: Option<(std::result::Result<Peer, String>, Instant)>,
}

impl Authorized {
    /// How long a `whois` answer is trusted.
    const TTL: Duration = Duration::from_secs(30);

    /// [`authorize`], answered from memory when `ip` was looked up recently,
    /// or by a lookup for `ip` that is already running.
    pub async fn authorize(&self, ip: IpAddr, owner: u64) -> Result<Peer> {
        self.authorize_with(ip, owner, Instant::now, authorize(ip, owner))
            .await
    }

    /// [`Authorized::authorize`] with the clock and the `whois` lookup
    /// passed in, so tests can control both. `lookup` runs only if no answer
    /// is remembered and no lookup is already running.
    async fn authorize_with(
        &self,
        ip: IpAddr,
        owner: u64,
        now: impl Fn() -> Instant,
        lookup: impl Future<Output = Result<Peer>>,
    ) -> Result<Peer> {
        let leading = match self.start(ip, owner, now()) {
            Start::Remembered(peer) => return Ok(peer),
            Start::Wait(mut answer) => {
                return match answer.wait_for(Option::is_some).await {
                    Ok(answer) => answer.clone().unwrap().map_err(|e| anyhow::anyhow!(e)),
                    Err(_) => bail!("the Tailscale lookup for {ip} was cancelled"),
                };
            }
            Start::Lead(leading) => leading,
        };
        let result = lookup.await;
        leading.finish(&result, now());
        result
    }

    /// Answers from memory, joins a running lookup, or registers a new one.
    fn start(&self, ip: IpAddr, owner: u64, now: Instant) -> Start<'_> {
        if let Some(peer) = self.get(ip, owner, now) {
            return Start::Remembered(peer);
        }
        let mut state = self.state.lock().unwrap();
        let key = (ip, owner);
        if let Some(lookup) = state.lookups.get(&key) {
            return Start::Wait(lookup.answer.clone());
        }
        let id = state.next_lookup;
        state.next_lookup += 1;
        let (answer, receiver) = watch::channel(None);
        state.lookups.insert(
            key,
            Lookup {
                id,
                answer: receiver,
            },
        );
        Start::Lead(Leading {
            cache: self,
            key,
            id,
            generation: state.generation,
            answer,
            outcome: None,
        })
    }

    /// The peer remembered for `ip` under `owner`, unless it has expired.
    fn get(&self, ip: IpAddr, owner: u64, now: Instant) -> Option<Peer> {
        let mut state = self.state.lock().unwrap();
        match state.entries.get(&ip) {
            Some(r) if r.owner == owner && now.saturating_duration_since(r.at) < Self::TTL => {
                return Some(r.peer.clone());
            }
            _ => {}
        }
        state.entries.remove(&ip);
        None
    }

    /// Whether the whois authorization cache holds no remembered answers.
    pub fn is_empty(&self) -> bool {
        self.state.lock().unwrap().entries.is_empty()
    }

    /// Forgets every answer and detaches lookups still running.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        state.entries.clear();
        state.lookups.clear();
    }
}

impl Leading<'_> {
    /// Ends the lookup with `result`, which arrived at `now`.
    fn finish(mut self, result: &Result<Peer>, now: Instant) {
        let shared = match result {
            Ok(peer) => Ok(peer.clone()),
            Err(e) => Err(format!("{e:#}")),
        };
        self.outcome = Some((shared, now));
    }
}

impl Drop for Leading<'_> {
    fn drop(&mut self) {
        let outcome = self.outcome.take();
        {
            let mut state = self.cache.state.lock().unwrap();
            // A clear may already have detached the lookup.
            if state
                .lookups
                .get(&self.key)
                .is_some_and(|lookup| lookup.id == self.id)
            {
                state.lookups.remove(&self.key);
            }
            if let Some((Ok(peer), now)) = &outcome {
                let (ip, owner) = self.key;
                state.keep(self.generation, ip, owner, peer.clone(), *now);
            }
        }
        if let Some((answer, _)) = outcome {
            self.answer.send_replace(Some(answer));
        }
    }
}

impl AuthorizedState {
    /// Keeps `peer` for `ip`, unless the cache was cleared since
    /// `generation`.
    fn keep(&mut self, generation: u64, ip: IpAddr, owner: u64, peer: Peer, now: Instant) {
        if self.generation != generation {
            return;
        }
        self.entries
            .retain(|_, r| now.saturating_duration_since(r.at) < Authorized::TTL);
        self.entries.insert(
            ip,
            Remembered {
                owner,
                peer,
                at: now,
            },
        );
    }
}

/// Tailscale's address ranges: 100.64.0.0/10 and fd7a:115c:a1e0::/48.
pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// The local IPv4 address list can change before the next Tailscale poll.
#[cfg(target_os = "linux")]
pub struct AddressChanges(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl AddressChanges {
    pub fn subscribe() -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: socket and bind use a fully initialized netlink address;
        // only a successful socket descriptor is transferred to OwnedFd.
        let socket = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let socket = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as _;
            address.nl_groups = libc::RTMGRP_IPV4_IFADDR as _;
            if libc::bind(
                socket.as_raw_fd(),
                (&raw const address).cast(),
                std::mem::size_of_val(&address) as _,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            socket
        };
        // SAFETY: OwnedFd keeps the same nonblocking socket open for the
        // lifetime of its registration.
        let registration = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(socket, tokio::io::Interest::READABLE)
        };
        Ok(Self(registration.map_err(|e| e.into_parts().1)?))
    }

    pub async fn changed(&self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;

        self.0
            .async_io(tokio::io::Interest::READABLE, |fd| {
                let mut message = [0u8; 4096];
                // SAFETY: recv writes at most message.len() bytes into a live buffer.
                let len = unsafe {
                    libc::recv(
                        fd.as_raw_fd(),
                        message.as_mut_ptr().cast(),
                        message.len(),
                        0,
                    )
                };
                if len < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(device: &str) -> Peer {
        Peer {
            device: device.into(),
            node: format!("n-{device}"),
            login: "alice@example.com".into(),
        }
    }

    /// A fake `whois` that counts lookups and answers only when the test
    /// says so.
    #[derive(Default)]
    struct Whois {
        calls: std::sync::atomic::AtomicUsize,
        answer: tokio::sync::Notify,
    }

    impl Whois {
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// A lookup that waits for [`Whois::answer`], then returns `outcome`.
        async fn lookup(&self, outcome: Result<Peer>) -> Result<Peer> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.answer.notified().await;
            outcome
        }

        /// A lookup that returns `outcome` at once.
        async fn answered(&self, outcome: Result<Peer>) -> Result<Peer> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            outcome
        }
    }

    /// Lets the futures joined with the test run until they block.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_lookup() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let call = || cache.authorize_with(ip, 7, Instant::now, whois.lookup(Ok(peer("pc"))));
        let (a, b, c, ()) = tokio::join!(call(), call(), call(), async {
            settle().await;
            whois.answer.notify_waiters();
        });
        assert_eq!(whois.calls(), 1);
        for result in [a, b, c] {
            assert_eq!(result.unwrap().device, "pc");
        }
    }

    #[tokio::test]
    async fn a_failed_shared_lookup_refuses_every_waiter_and_is_not_kept() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let call = || {
            let failed = Err(anyhow::anyhow!("tailscale whois: no such peer"));
            cache.authorize_with(ip, 7, Instant::now, whois.lookup(failed))
        };
        let (a, b, c, ()) = tokio::join!(call(), call(), call(), async {
            settle().await;
            whois.answer.notify_waiters();
        });
        assert_eq!(whois.calls(), 1);
        for result in [a, b, c] {
            assert!(result.unwrap_err().to_string().contains("no such peer"));
        }
        let next = cache
            .authorize_with(ip, 7, Instant::now, whois.answered(Ok(peer("pc"))))
            .await;
        assert_eq!(next.unwrap().device, "pc");
        assert_eq!(whois.calls(), 2, "the failure wasn't remembered");
    }

    #[tokio::test]
    async fn a_cancelled_shared_lookup_refuses_its_waiters() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let mut leader =
            Box::pin(cache.authorize_with(ip, 7, Instant::now, whois.lookup(Ok(peer("pc")))));
        tokio::select! { _ = &mut leader => unreachable!(), () = settle() => {} }
        let waiter = cache.authorize_with(ip, 7, Instant::now, whois.lookup(Ok(peer("pc"))));
        tokio::pin!(waiter);
        tokio::select! { _ = &mut waiter => unreachable!(), () = settle() => {} }
        // The leader is dropped mid-lookup, the way a timed-out handshake
        // drops it.
        drop(leader);
        let waiter = waiter.await;
        assert!(waiter.is_err());
        assert_eq!(whois.calls(), 1);
        let next = cache
            .authorize_with(ip, 7, Instant::now, whois.answered(Ok(peer("pc"))))
            .await;
        assert_eq!(next.unwrap().device, "pc");
        assert_eq!(whois.calls(), 2);
    }

    #[tokio::test]
    async fn a_lookup_running_across_a_clear_is_not_kept() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let (before, ()) = tokio::join!(
            cache.authorize_with(ip, 7, Instant::now, whois.lookup(Ok(peer("pc")))),
            async {
                settle().await;
                cache.clear();
                whois.answer.notify_waiters();
            }
        );
        assert_eq!(before.unwrap().device, "pc");
        let after = cache
            .authorize_with(ip, 7, Instant::now, whois.answered(Ok(peer("pc"))))
            .await;
        assert!(after.is_ok());
        assert_eq!(
            whois.calls(),
            2,
            "the answer from before the clear wasn't kept"
        );
    }

    #[tokio::test]
    async fn callers_after_a_clear_do_not_join_the_old_lookup() {
        let cache = Authorized::default();
        let (old, new) = (Whois::default(), Whois::default());
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let (before, after, ()) = tokio::join!(
            cache.authorize_with(ip, 7, Instant::now, old.lookup(Ok(peer("old")))),
            async {
                settle().await;
                cache.clear();
                cache
                    .authorize_with(ip, 7, Instant::now, new.lookup(Ok(peer("new"))))
                    .await
            },
            async {
                settle().await;
                settle().await;
                old.answer.notify_waiters();
                settle().await;
                new.answer.notify_waiters();
            }
        );
        assert_eq!(before.unwrap().device, "old");
        assert_eq!(after.unwrap().device, "new");
        assert_eq!((old.calls(), new.calls()), (1, 1));
    }

    #[tokio::test]
    async fn different_addresses_look_up_independently() {
        let cache = Authorized::default();
        let (slow, fast) = (Whois::default(), Whois::default());
        let (a, b): (IpAddr, IpAddr) = (
            "100.64.0.20".parse().unwrap(),
            "100.64.0.21".parse().unwrap(),
        );
        let held = cache.authorize_with(a, 7, Instant::now, slow.lookup(Ok(peer("pc"))));
        tokio::pin!(held);
        tokio::select! { _ = &mut held => unreachable!(), () = settle() => {} }
        let other = cache
            .authorize_with(b, 7, Instant::now, fast.answered(Ok(peer("mac"))))
            .await;
        assert_eq!(other.unwrap().device, "mac", "b doesn't wait behind a");
        assert_eq!((slow.calls(), fast.calls()), (1, 1));
    }

    #[tokio::test]
    async fn a_remembered_answer_expires_after_30_seconds() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let t0 = Instant::now();
        let clock = std::cell::Cell::new(t0);
        let call = || cache.authorize_with(ip, 7, || clock.get(), whois.answered(Ok(peer("pc"))));
        call().await.unwrap();
        clock.set(t0 + Duration::from_secs(29));
        call().await.unwrap();
        assert_eq!(whois.calls(), 1);
        clock.set(t0 + Duration::from_secs(30));
        call().await.unwrap();
        assert_eq!(whois.calls(), 2);
    }

    #[tokio::test]
    async fn another_owner_never_gets_an_answer_for_a_different_owner() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let ip: IpAddr = "100.64.0.20".parse().unwrap();
        let refused = || Err(anyhow::anyhow!("belongs to someone else"));
        // Not from a running lookup...
        let (mine, theirs, ()) = tokio::join!(
            cache.authorize_with(ip, 7, Instant::now, whois.lookup(Ok(peer("pc")))),
            cache.authorize_with(ip, 8, Instant::now, whois.lookup(refused())),
            async {
                settle().await;
                whois.answer.notify_waiters();
            }
        );
        assert!(mine.is_ok());
        assert!(theirs.is_err());
        assert_eq!(whois.calls(), 2);
        // ...nor from memory.
        let theirs = cache
            .authorize_with(ip, 8, Instant::now, whois.answered(refused()))
            .await;
        assert!(theirs.is_err());
        assert_eq!(whois.calls(), 3);
    }

    #[tokio::test]
    async fn clearing_forgets_remembered_answers() {
        let cache = Authorized::default();
        let whois = Whois::default();
        let (a, b): (IpAddr, IpAddr) = (
            "100.64.0.20".parse().unwrap(),
            "100.64.0.21".parse().unwrap(),
        );
        let call = |ip, device| {
            cache.authorize_with(ip, 7, Instant::now, whois.answered(Ok(peer(device))))
        };
        call(a, "pc").await.unwrap();
        call(b, "mac").await.unwrap();
        call(a, "pc").await.unwrap();
        assert_eq!(whois.calls(), 2, "answers are remembered before the clear");
        // The host's identity changes.
        cache.clear();
        assert_eq!(call(a, "pc").await.unwrap().device, "pc");
        assert_eq!(call(b, "mac").await.unwrap().device, "mac");
        assert_eq!(whois.calls(), 4, "both were looked up again");
        call(b, "mac").await.unwrap();
        assert_eq!(whois.calls(), 4, "answers after the clear are remembered");
    }

    #[test]
    fn tailnet_ranges() {
        assert!(is_tailnet_ip("100.64.0.10".parse().unwrap()));
        assert!(is_tailnet_ip("100.127.255.255".parse().unwrap()));
        assert!(!is_tailnet_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("100.63.0.1".parse().unwrap()));
        assert!(!is_tailnet_ip("192.168.1.6".parse().unwrap()));
        assert!(is_tailnet_ip("fd7a:115c:a1e0::10".parse().unwrap()));
        assert!(!is_tailnet_ip("fd7a:115c:a1e1::1".parse().unwrap()));
    }

    #[test]
    fn last_seen() {
        let seen = |at: &str| {
            Node {
                last_seen: at.into(),
                ..Default::default()
            }
            .last_seen()
        };
        assert_eq!(seen("2026-11-30T14:28:35.1Z"), Some(1_796_048_915));
        assert_eq!(seen("0001-01-01T00:00:00Z"), None);
        assert_eq!(seen(""), None);
    }

    #[test]
    fn parses_status() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","DNSName":"me.tail.ts.net.","OS":"linux","UserID":7,"TailscaleIPs":["100.64.0.10"],"Online":true},
            "Peer":{"k":{"HostName":"Room-PC","DNSName":"room-pc.tail.ts.net.","OS":"windows","UserID":7,"TailscaleIPs":["100.64.0.20","fd7a:115c:a1e0::1"],"Online":true,"Relay":"sin","CurAddr":"192.168.1.6:41641","Tags":null}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let pc = s.find("room-pc").unwrap();
        assert_eq!(pc.ipv4(), Some("100.64.0.20".parse().unwrap()));
        assert_eq!(pc.path(), Path::Direct("192.168.1.6:41641".into()));
        assert!(s.find("ROOM-PC.tail.ts.net.").is_some());
        assert!(s.find("100.64.0.20").is_some());
        assert!(s.find("nobody").is_none());
        assert_eq!(pc.dns(), "room-pc.tail.ts.net");
    }

    #[test]
    fn phones_and_tablets_are_not_hosts() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","UserID":7,"TailscaleIPs":["100.64.0.10"]},
            "Peer":{
              "a":{"HostName":"pc","OS":"windows","UserID":7,"TailscaleIPs":["100.64.0.20"]},
              "b":{"HostName":"pixel","OS":"android","UserID":7,"TailscaleIPs":["100.64.0.21"]},
              "c":{"HostName":"ipad","OS":"iOS","UserID":7,"TailscaleIPs":["100.64.0.22"]},
              "d":{"HostName":"mac","OS":"macOS","UserID":7,"TailscaleIPs":["100.64.0.23"]}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let mut hosts: Vec<_> = s.hosts().map(|n| n.host_name.as_str()).collect();
        hosts.sort();
        assert_eq!(hosts, ["mac", "pc"]);
        assert_eq!(s.owned_peers().count(), 4);
    }

    #[test]
    fn only_untagged_devices_of_the_same_user_are_owned() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","UserID":7,"TailscaleIPs":["100.64.0.10"]},
            "Peer":{
              "a":{"HostName":"mine","UserID":7,"TailscaleIPs":["100.64.0.20"]},
              "b":{"HostName":"server","UserID":7,"Tags":["tag:server"],"TailscaleIPs":["100.64.0.21"]},
              "c":{"HostName":"theirs","UserID":8,"TailscaleIPs":["100.64.0.22"]}}}"#;
        let s: Status = serde_json::from_str(json).unwrap();
        let owned = |name| s.owns(s.find(name).unwrap());
        assert!(owned("mine"));
        assert!(owned("me"));
        assert!(!owned("server"));
        assert!(!owned("theirs"));
    }

    #[test]
    fn parses_snapshot_and_prefs_with_null_fields() {
        let status_json = br#"{"BackendState":"Stopped","AuthURL":"https://login.tailscale.com/a/abc123","Health":null,"Self":{"HostName":"mac","OS":"macOS","TailscaleIPs":null}}"#;
        let snap = parse_snapshot(status_json).unwrap();
        assert_eq!(snap.backend_state, "Stopped");
        assert!(!snap.running());
        assert!(snap.self_node.tailscale_ips.is_empty());
        assert!(snap.health.is_empty());
        assert_eq!(snap.auth_url, "https://login.tailscale.com/a/abc123");

        let prefs_json = br#"{"CorpDNS":false,"WantRunning":false,"LoggedOut":false,"ShieldsUp":true,"RouteAll":true,"ExitNodeID":"n123","ExitNodeAllowLANAccess":true,"OperatorUser":"alice","Config":{"UserProfile":{"LoginName":"me@example.com","DisplayName":"Me"}}}"#;
        let prefs = parse_prefs(prefs_json).unwrap();
        assert!(prefs.shields_up);
        assert!(!prefs.corp_dns);
        assert!(prefs.route_all);
        assert_eq!(prefs.exit_node(), Some("n123"));
        assert!(prefs.exit_node_allow_lan_access);
        assert_eq!(prefs.account(), Some("me@example.com"));
        assert_eq!(prefs.operator_user, "alice");
    }

    #[test]
    fn detects_elevation_and_extracts_login_urls() {
        assert!(needs_elevation(
            "tailscale set --shields-up=false: Access denied: set access denied; use --operator=$USER"
        ));
        assert!(needs_elevation("must be run as root"));
        assert!(!needs_elevation("Tailscale is stopped."));
        assert_eq!(
            extract_url("To authenticate, visit:\n\thttps://login.tailscale.com/a/1234abcd.\n"),
            Some("https://login.tailscale.com/a/1234abcd".into())
        );
        assert_eq!(extract_url("no link here"), None);
    }

    #[test]
    fn sanitize_label_strips_control_characters() {
        assert_eq!(sanitize_label("room-pc"), "room-pc");
        assert_eq!(sanitize_label("evil\nINFO fake"), "evil?INFO fake");
        assert_eq!(sanitize_label("a\tb\rc"), "a?b?c");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn run_command_loop_keeps_process_fd_count_flat() {
        let count_fds = || -> (usize, usize) {
            let mut total = 0usize;
            let mut eventfds = 0usize;
            for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
                total += 1;
                if std::fs::read_link(entry.path())
                    .ok()
                    .and_then(|p| p.to_str().map(|s| s.contains("eventfd")))
                    .unwrap_or(false)
                {
                    eventfds += 1;
                }
            }
            (total, eventfds)
        };
        let bin = std::path::Path::new("/bin/true");
        // Warm up signal/process driver once before measuring.
        run_command(bin, &[], Duration::from_secs(3)).await.unwrap();
        // Tests running beside this one open files too, so one noisy round
        // proves nothing. A leak grows by 50 or more in every round.
        let mut rounds = Vec::new();
        for _ in 0..5 {
            let (before_total, before_eventfds) = count_fds();
            for _ in 0..50 {
                run_command(bin, &[], Duration::from_secs(3)).await.unwrap();
            }
            let (after_total, after_eventfds) = count_fds();
            let grown = (
                after_total.saturating_sub(before_total),
                after_eventfds.saturating_sub(before_eventfds),
            );
            if grown.0 < 16 && grown.1 < 8 {
                return;
            }
            rounds.push(grown);
        }
        panic!("(fds, eventfds) grew in every round of 50 commands: {rounds:?}");
    }
}
