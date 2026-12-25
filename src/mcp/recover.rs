//! Reach and recover an overloaded device over the direct cable, LAN, or Tailscale.
//!
//! - **Diagnose (read-only).** Tries the direct cable, then other LAN
//!   addresses, then Tailscale, one connection at a time, each with a patient
//!   banner timeout, and goes round again until a total time limit. A route is
//!   `unreachable`, `accepting_tcp_no_answer` ("probably overloaded", never
//!   "offline"), `login_refused`, `working` or `not_tried`. Once in, one SSH
//!   session reports load, memory, swap, memory pressure, the largest
//!   processes, running builds and recent out-of-memory kills. Linux, macOS
//!   and Windows devices each get their own command.
//! - **Jobs.** A wait longer than a tool call should block for runs as a job
//!   recorded in `<data_dir>/recover-jobs/<job_id>.json`, which the caller
//!   checks with `status`.
//! - **Relieve (only when asked).** Pauses (`SIGSTOP`) the builds that
//!   Computer Link's own updater started, found by the updater's build tree
//!   and checked again by name before each signal, and always leaves a waiter
//!   on the device that resumes them (`SIGCONT`). It never ends a process,
//!   takes no PIDs from the caller, and changes no swap or system setting.
//!   Linux and macOS devices only.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::Command;

use super::Reply;
use super::ssh::{self, SshIdentity};
use crate::lan::{self, Route};
use crate::{settings, traffic};

pub(crate) const DEFAULT_BANNER_TIMEOUT_SECS: u64 = 15;
pub(crate) const MAX_BANNER_TIMEOUT_SECS: u64 = 120;
pub(crate) const DEFAULT_TOTAL_TIMEOUT_SECS: u64 = 60;
pub(crate) const SYNC_MAX_TOTAL_TIMEOUT_SECS: u64 = 60;
pub(crate) const MAX_TOTAL_TIMEOUT_SECS: u64 = 900;
pub(crate) const DEFAULT_RESUME_AFTER_SECS: u64 = 180;
pub(crate) const MIN_RESUME_AFTER_SECS: u64 = 10;
pub(crate) const MAX_RESUME_AFTER_SECS: u64 = 900;
const TCP_CONNECT_CAP: Duration = Duration::from_secs(3);
/// How long to leave an overloaded computer alone between rounds of attempts.
const RETRY_PAUSE: Duration = Duration::from_secs(5);
/// How long after its time limit a job may still be writing its result.
const JOB_GRACE_SECS: u64 = 30;
const JOB_KEEP: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    DirectCable,
    Lan,
    Tailscale,
}

impl RouteKind {
    fn label(self) -> &'static str {
        match self {
            RouteKind::DirectCable => "direct cable",
            RouteKind::Lan => "LAN",
            RouteKind::Tailscale => "Tailscale",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteState {
    Unreachable,
    AcceptingTcpNoAnswer,
    LoginRefused,
    Working,
    /// An earlier route already worked, so this one was left alone.
    NotTried,
}

impl RouteState {
    pub fn description(self) -> &'static str {
        match self {
            RouteState::Unreachable => "unreachable",
            RouteState::AcceptingTcpNoAnswer => {
                "probably overloaded (accepting TCP but not answering SSH)"
            }
            RouteState::LoginRefused => "login refused",
            RouteState::Working => "working",
            RouteState::NotTried => "not tried (an earlier route worked)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRoute {
    pub kind: RouteKind,
    pub address: IpAddr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteAttempt {
    pub kind: RouteKind,
    pub address: String,
    pub state: RouteState,
    pub description: String,
    /// How many connections were made to this route, one after another.
    #[serde(default)]
    pub attempts: u32,
    /// How long the last attempt took.
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl RouteAttempt {
    fn not_tried(route: &CandidateRoute) -> Self {
        Self {
            kind: route.kind,
            address: route.address.to_string(),
            state: RouteState::NotTried,
            description: RouteState::NotTried.description().to_owned(),
            attempts: 0,
            elapsed_ms: 0,
            detail: None,
        }
    }

    fn record(&mut self, state: RouteState, started: Instant, detail: Option<String>) {
        self.state = state;
        self.description = state.description().to_owned();
        self.attempts += 1;
        self.elapsed_ms = started.elapsed().as_millis() as u64;
        self.detail = detail;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub state: String,
    pub rss_mib: u64,
    pub comm: String,
    pub args: String,
    /// The command line looks like a build Computer Link's updater started.
    /// `relieve` checks again on the device before it pauses anything.
    pub computer_link_updater: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostDiagnostics {
    pub load_1m: Option<f64>,
    pub load_5m: Option<f64>,
    pub load_15m: Option<f64>,
    /// Windows has no load average, so it reports CPU use instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u32>,
    pub cpus: Option<u32>,
    pub mem_total_mib: Option<u64>,
    pub mem_available_mib: Option<u64>,
    pub swap_total_mib: Option<u64>,
    pub swap_free_mib: Option<u64>,
    pub memory_pressure: Vec<String>,
    pub largest_processes: Vec<ProcessEntry>,
    pub competing_builds: Vec<ProcessEntry>,
    pub recent_oom_kills: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnoseReport {
    pub device: String,
    pub port: u16,
    /// One line saying what the routes add up to.
    #[serde(default)]
    pub summary: String,
    /// The time limit ran out while a route still looked alive.
    pub timed_out: bool,
    pub working_route: Option<RouteAttempt>,
    pub routes: Vec<RouteAttempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<HostDiagnostics>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedProcess {
    pub pid: u32,
    pub comm: String,
    pub args: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelieveReport {
    pub device: String,
    pub route: RouteAttempt,
    pub paused: Vec<PausedProcess>,
    /// Build processes that were left running because Computer Link's
    /// updater did not start them.
    pub skipped: Vec<PausedProcess>,
    pub auto_resume_after_seconds: u64,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeReport {
    pub device: String,
    pub route: RouteAttempt,
    pub resumed: Vec<PausedProcess>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverJob {
    pub job_id: String,
    pub device: String,
    /// `running`, `done`, `timed_out`, `failed` or `abandoned`.
    pub status: String,
    pub started_unix: u64,
    pub banner_timeout_seconds: u64,
    pub total_timeout_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<DiagnoseReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Subcommand)]
pub enum RecoverCommand {
    /// Read-only LAN/Tailscale reachability and overload diagnosis (one connection at a time).
    Diagnose {
        /// Device name from `cl devices`, MagicDNS name, or Tailscale IP.
        device: String,
        #[arg(long, short)]
        user: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Seconds to wait for an SSH banner on each route (1-120).
        #[arg(long, default_value_t = DEFAULT_BANNER_TIMEOUT_SECS)]
        banner_timeout: u64,
        /// Total seconds budget across sequential attempts (1-900).
        #[arg(long, default_value_t = DEFAULT_TOTAL_TIMEOUT_SECS)]
        total_timeout: u64,
        /// Run as a background job and print its job_id immediately.
        #[arg(long)]
        background: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check the status of a background `cl recover diagnose` job.
    Status {
        job_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Pause (SIGSTOP) only Computer Link's own update builds, with mandatory automatic resume.
    Relieve {
        device: String,
        /// Seconds until the paused Computer Link update builds automatically resume (10-900).
        #[arg(long, default_value_t = DEFAULT_RESUME_AFTER_SECS)]
        resume_after: u64,
        #[arg(long, short)]
        user: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        #[arg(long, default_value_t = DEFAULT_BANNER_TIMEOUT_SECS)]
        banner_timeout: u64,
        #[arg(long, default_value_t = DEFAULT_TOTAL_TIMEOUT_SECS)]
        total_timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// Resume (SIGCONT) paused Computer Link update builds early.
    Resume {
        device: String,
        #[arg(long, short)]
        user: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        #[arg(long, default_value_t = DEFAULT_BANNER_TIMEOUT_SECS)]
        banner_timeout: u64,
        #[arg(long, default_value_t = DEFAULT_TOTAL_TIMEOUT_SECS)]
        total_timeout: u64,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct McpArgs {
    #[serde(default = "default_action")]
    pub(super) action: String,
    pub(super) device: Option<String>,
    pub(super) job_id: Option<String>,
    pub(super) user: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) banner_timeout_seconds: Option<u64>,
    pub(super) total_timeout_seconds: Option<u64>,
    #[serde(default)]
    pub(super) background: bool,
    pub(super) resume_after_seconds: Option<u64>,
}

fn default_action() -> String {
    "diagnose".to_owned()
}

pub(super) async fn run_mcp(args: McpArgs) -> Result<Reply> {
    let banner = args
        .banner_timeout_seconds
        .unwrap_or(DEFAULT_BANNER_TIMEOUT_SECS);
    let total = args
        .total_timeout_seconds
        .unwrap_or(DEFAULT_TOTAL_TIMEOUT_SECS);
    match args.action.as_str() {
        "status" => {
            let job_id = args
                .job_id
                .as_deref()
                .context("supply `job_id` for action `status`")?;
            let job = load_job(job_id)?;
            Reply::ok(serde_json::to_string_pretty(&job)?)
        }
        "diagnose" => {
            let device = args
                .device
                .as_deref()
                .context("supply `device` for action `diagnose`")?;
            validate_timeouts(banner, total)?;
            if args.background || total > SYNC_MAX_TOTAL_TIMEOUT_SECS {
                let job = start_background_diagnose(
                    device,
                    args.user,
                    args.port,
                    Duration::from_secs(banner),
                    Duration::from_secs(total),
                )
                .await?;
                return Reply::ok(serde_json::to_string_pretty(&job)?);
            }
            let report = diagnose_device(
                device,
                args.user,
                args.port,
                Duration::from_secs(banner),
                Duration::from_secs(total),
            )
            .await?;
            Reply::ok(serde_json::to_string_pretty(&report)?)
        }
        "relieve" => {
            let device = args
                .device
                .as_deref()
                .context("supply `device` for action `relieve`")?;
            let resume_after = args
                .resume_after_seconds
                .unwrap_or(DEFAULT_RESUME_AFTER_SECS);
            validate_timeouts(banner, total)?;
            validate_resume_after(resume_after)?;
            let report = relieve_device(
                device,
                args.user,
                args.port,
                Duration::from_secs(banner),
                Duration::from_secs(total),
                resume_after,
            )
            .await?;
            Reply::ok(serde_json::to_string_pretty(&report)?)
        }
        "resume" => {
            let device = args
                .device
                .as_deref()
                .context("supply `device` for action `resume`")?;
            validate_timeouts(banner, total)?;
            let report = resume_device(
                device,
                args.user,
                args.port,
                Duration::from_secs(banner),
                Duration::from_secs(total),
            )
            .await?;
            Reply::ok(serde_json::to_string_pretty(&report)?)
        }
        other => bail!("unknown action `{other}`: use diagnose, status, relieve, or resume"),
    }
}

pub async fn run_cli(command: RecoverCommand) -> Result<()> {
    match command {
        RecoverCommand::Diagnose {
            device,
            user,
            port,
            banner_timeout,
            total_timeout,
            background,
            json,
        } => {
            validate_timeouts(banner_timeout, total_timeout)?;
            if background {
                let job = spawn_detached_cli_diagnose(
                    &device,
                    user.as_deref(),
                    port,
                    banner_timeout,
                    total_timeout,
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&job)?);
                } else {
                    println!(
                        "Started background diagnose job {} for {} (check with `cl recover status {}`)",
                        job.job_id, job.device, job.job_id
                    );
                }
                return Ok(());
            }
            let report = diagnose_device(
                &device,
                user,
                port,
                Duration::from_secs(banner_timeout),
                Duration::from_secs(total_timeout),
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_diagnose_report(&report);
            }
            Ok(())
        }
        RecoverCommand::Status { job_id, json } => {
            let job = load_job(&job_id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&job)?);
            } else {
                println!("Job {} ({}): {}", job.job_id, job.device, job.status);
                if let Some(report) = &job.report {
                    print_diagnose_report(report);
                }
                if let Some(err) = &job.error {
                    println!("Error: {err}");
                }
            }
            Ok(())
        }
        RecoverCommand::Relieve {
            device,
            resume_after,
            user,
            port,
            banner_timeout,
            total_timeout,
            json,
        } => {
            validate_timeouts(banner_timeout, total_timeout)?;
            validate_resume_after(resume_after)?;
            let report = relieve_device(
                &device,
                user,
                port,
                Duration::from_secs(banner_timeout),
                Duration::from_secs(total_timeout),
                resume_after,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} over {} ({}): {}",
                    report.device,
                    report.route.kind.label(),
                    report.route.address,
                    report.note
                );
                for p in &report.paused {
                    println!("  paused pid {} ({}): {}", p.pid, p.comm, p.args);
                }
                for p in &report.skipped {
                    println!("  left running pid {} ({}): {}", p.pid, p.comm, p.args);
                }
            }
            Ok(())
        }
        RecoverCommand::Resume {
            device,
            user,
            port,
            banner_timeout,
            total_timeout,
            json,
        } => {
            validate_timeouts(banner_timeout, total_timeout)?;
            let report = resume_device(
                &device,
                user,
                port,
                Duration::from_secs(banner_timeout),
                Duration::from_secs(total_timeout),
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} over {} ({}): {}",
                    report.device,
                    report.route.kind.label(),
                    report.route.address,
                    report.note
                );
                for p in &report.resumed {
                    println!("  resumed pid {} ({}): {}", p.pid, p.comm, p.args);
                }
            }
            Ok(())
        }
    }
}

/// Internal entry point for detached CLI background diagnose jobs.
pub async fn run_background_job_file(
    job_id: &str,
    device: &str,
    user: Option<String>,
    port: Option<u16>,
    banner_timeout: u64,
    total_timeout: u64,
) -> Result<()> {
    let mut job = load_job(job_id)?;
    match diagnose_device(
        device,
        user,
        port,
        Duration::from_secs(banner_timeout),
        Duration::from_secs(total_timeout),
    )
    .await
    {
        Ok(report) => {
            job.status = if report.timed_out {
                "timed_out".to_owned()
            } else {
                "done".to_owned()
            };
            job.report = Some(report);
        }
        Err(e) => {
            job.status = "failed".to_owned();
            job.error = Some(format!("{e:#}"));
        }
    }
    save_job(&job)
}

fn validate_timeouts(banner_secs: u64, total_secs: u64) -> Result<()> {
    ensure!(
        (1..=MAX_BANNER_TIMEOUT_SECS).contains(&banner_secs),
        "banner_timeout_seconds must be between 1 and {MAX_BANNER_TIMEOUT_SECS}"
    );
    ensure!(
        (1..=MAX_TOTAL_TIMEOUT_SECS).contains(&total_secs),
        "total_timeout_seconds must be between 1 and {MAX_TOTAL_TIMEOUT_SECS}"
    );
    Ok(())
}

fn validate_resume_after(resume_after: u64) -> Result<()> {
    ensure!(
        (MIN_RESUME_AFTER_SECS..=MAX_RESUME_AFTER_SECS).contains(&resume_after),
        "resume_after_seconds must be between {MIN_RESUME_AFTER_SECS} and {MAX_RESUME_AFTER_SECS}"
    );
    Ok(())
}

/// Orders candidate routes strictly: direct cable first, then other LAN
/// addresses, then Tailscale. Never duplicates an IP.
pub(crate) fn order_candidate_routes(
    local_addrs: &[(Ipv4Addr, u8, Option<traffic::Medium>)],
    saved_lan_ips: &[Ipv4Addr],
    tailscale_ip: Option<IpAddr>,
) -> Vec<CandidateRoute> {
    let local_pairs: Vec<(Ipv4Addr, u8)> = local_addrs
        .iter()
        .map(|&(ip, prefix, _)| (ip, prefix))
        .collect();
    let matched = lan::routes(&local_pairs, saved_lan_ips);
    let mut direct = Vec::new();
    let mut other_lan = Vec::new();
    let mut seen = HashSet::new();

    for (mine, theirs) in matched {
        let addr = IpAddr::V4(theirs);
        if !seen.insert(addr) {
            continue;
        }
        let meta = local_addrs.iter().find(|&&(ip, _, _)| ip == mine);
        let is_direct = meta.is_some_and(|&(_, prefix, medium)| {
            prefix >= 30 || (medium == Some(traffic::Medium::Ethernet) && mine.octets()[0] == 10)
        });
        if is_direct {
            direct.push(CandidateRoute {
                kind: RouteKind::DirectCable,
                address: addr,
            });
        } else {
            other_lan.push(CandidateRoute {
                kind: RouteKind::Lan,
                address: addr,
            });
        }
    }

    // Include any saved LAN IPs that weren't matched by prefix (e.g. routed LAN).
    for &ip in saved_lan_ips {
        let addr = IpAddr::V4(ip);
        if lan::is_lan(ip) && seen.insert(addr) {
            other_lan.push(CandidateRoute {
                kind: RouteKind::Lan,
                address: addr,
            });
        }
    }

    let mut ordered = direct;
    ordered.extend(other_lan);
    if let Some(ts) = tailscale_ip
        && seen.insert(ts)
    {
        ordered.push(CandidateRoute {
            kind: RouteKind::Tailscale,
            address: ts,
        });
    }
    ordered
}

fn gather_candidate_routes(
    name: &str,
    device: &str,
    tailscale_ip: Option<IpAddr>,
) -> Vec<CandidateRoute> {
    let local_addrs: Vec<(Ipv4Addr, u8, Option<traffic::Medium>)> = lan::addresses()
        .into_iter()
        .map(|(_, ip, prefix)| (ip, prefix, traffic::medium_for_ip(ip)))
        .collect();
    let saved = lan::saved::find_host(name).or_else(|| lan::saved::find_host(device));
    let saved_ips = saved
        .as_ref()
        .map(|s| s.addresses.as_slice())
        .unwrap_or(&[]);
    let ts = tailscale_ip.or_else(|| saved.as_ref().and_then(|s| s.tailscale));
    order_candidate_routes(&local_addrs, saved_ips, ts)
}

#[derive(Debug, PartialEq, Eq)]
enum BannerProbe {
    Unreachable(String),
    AcceptingTcpNoAnswer(String),
    Banner(String),
}

/// Opens a single TCP connection to `addr` and waits up to `banner_timeout` for
/// an `SSH-` banner line. Distinguishes unreachable from accepting-TCP-no-banner
/// ("probably overloaded").
async fn probe_ssh_banner(
    addr: SocketAddr,
    tcp_timeout: Duration,
    banner_timeout: Duration,
) -> BannerProbe {
    let stream = match tokio::time::timeout(tcp_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return BannerProbe::Unreachable(e.to_string()),
        Err(_) => {
            return BannerProbe::Unreachable(format!(
                "TCP connect timed out after {} ms",
                tcp_timeout.as_millis()
            ));
        }
    };
    let mut stream = stream;
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0u8; 128];
    let deadline = Instant::now() + banner_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return BannerProbe::AcceptingTcpNoAnswer(format!(
                "accepted TCP but sent no SSH banner within {} s",
                banner_timeout.as_secs()
            ));
        }
        match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => {
                return BannerProbe::AcceptingTcpNoAnswer(
                    "accepted TCP and closed before sending an SSH banner".to_owned(),
                );
            }
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(line) = text.lines().next()
                    && line.starts_with("SSH-")
                {
                    return BannerProbe::Banner(line.trim().to_owned());
                }
                if buf.len() >= 256 || text.contains('\n') {
                    return BannerProbe::AcceptingTcpNoAnswer(
                        "accepted TCP but did not return an SSH banner".to_owned(),
                    );
                }
            }
            Ok(Err(e)) => {
                return BannerProbe::AcceptingTcpNoAnswer(format!(
                    "accepted TCP but banner read failed: {e}"
                ));
            }
            Err(_) => {
                return BannerProbe::AcceptingTcpNoAnswer(format!(
                    "accepted TCP but sent no SSH banner within {} s",
                    banner_timeout.as_secs()
                ));
            }
        }
    }
}

/// What an `ssh` run that got as far as the banner says about its route.
/// Exit code 255 is ssh's own failure. Any other code is the remote
/// command's, so the login worked.
fn classify_ssh_exit(code: Option<i32>, stderr: &str) -> (RouteState, Option<String>) {
    if code != Some(255) {
        return (RouteState::Working, None);
    }
    let stderr = stderr.trim();
    let state = if stderr.contains("Permission denied")
        || stderr.contains("Host key verification failed")
    {
        RouteState::LoginRefused
    } else {
        RouteState::AcceptingTcpNoAnswer
    };
    let detail = if stderr.is_empty() {
        "ssh could not finish connecting".to_owned()
    } else {
        stderr.to_owned()
    };
    (state, Some(detail))
}

fn build_recovery_ssh(
    ip: IpAddr,
    port: u16,
    identity: &SshIdentity,
    user: Option<&str>,
    connect_timeout_secs: u64,
    remote_cmd: &str,
) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-T",
        "-a",
        "-x",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oClearAllForwardings=yes",
        "-oForkAfterAuthentication=no",
        "-oPermitLocalCommand=no",
        "-oTunnel=no",
        "-oProxyCommand=none",
        "-oProxyJump=none",
        "-oRemoteCommand=none",
        "-oIgnoreUnknown=WarnWeakCrypto",
        "-oWarnWeakCrypto=no",
    ])
    .arg(format!("-oConnectTimeout={}", connect_timeout_secs.max(1)))
    .arg(format!("-oHostName={ip}"))
    .arg("-p")
    .arg(port.to_string());
    if let Some(alias) = &identity.host_key_alias {
        ssh.arg(format!("-oHostKeyAlias={alias}"));
    }
    if let Some(user) = user {
        ssh.arg("-l").arg(user);
    }
    ssh.arg("--")
        .arg(&identity.ssh_host)
        .arg(remote_cmd)
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    ssh.creation_flags(crate::CREATE_NO_WINDOW);
    ssh
}

/// The system a device runs, which decides the diagnostics command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteOs {
    Linux,
    Mac,
    Windows,
}

impl RemoteOs {
    /// From the name Tailscale reports (`linux`, `macOS`, `windows`).
    pub(crate) fn from_name(os: &str) -> Self {
        let os = os.to_ascii_lowercase();
        if os.contains("windows") {
            RemoteOs::Windows
        } else if os.contains("mac") || os.contains("darwin") {
            RemoteOs::Mac
        } else {
            RemoteOs::Linux
        }
    }

    fn diagnose_command(self) -> String {
        match self {
            RemoteOs::Linux => LINUX_DIAGNOSE_SCRIPT.to_owned(),
            RemoteOs::Mac => MAC_DIAGNOSE_SCRIPT.to_owned(),
            RemoteOs::Windows => powershell_command(WINDOWS_DIAGNOSE_SCRIPT),
        }
    }
}

/// Read-only. Everything comes from one SSH session, so a starved computer
/// is asked to start as little as possible. Every system prints the same
/// sections for [`parse_diagnostics`].
const LINUX_DIAGNOSE_SCRIPT: &str = r#"sh -c '
echo "===LOAD==="
cat /proc/loadavg 2>/dev/null
echo "CPUS=$(nproc 2>/dev/null)"
echo "===MEM==="
grep -E "^(MemTotal|MemAvailable|SwapTotal|SwapFree):" /proc/meminfo 2>/dev/null
echo "===PSI==="
cat /proc/pressure/memory 2>/dev/null
echo "===PROCS==="
ps -A -o pid=,ppid=,stat=,rss=,ucomm=,args= --sort=-rss 2>/dev/null | head -n 16
echo "===BUILDS==="
ps -A -o pid=,ppid=,stat=,rss=,ucomm=,args= 2>/dev/null | awk "\$5 ~ /^(cargo|rustc|cc|cc1|cc1plus|ld|lld|ld\.lld|rust-lld|collect2)$/ { print }"
echo "===OOM==="
(dmesg -T 2>/dev/null || journalctl -k -n 500 --no-pager 2>/dev/null) | grep -iE "out of memory: killed|oom-killer|oom-kill:|killed process" | tail -n 15
true
'"#;

const MAC_DIAGNOSE_SCRIPT: &str = r#"sh -c '
echo "===LOAD==="
sysctl -n vm.loadavg 2>/dev/null | tr -d "{}"
echo "CPUS=$(sysctl -n hw.ncpu 2>/dev/null)"
echo "===MEM==="
echo "MemTotal: $(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1024 )) kB"
vm_stat 2>/dev/null | awk "/page size of/ { for (i = 1; i <= NF; i++) if (\$i + 0 > 0) ps = \$i } /Pages (free|inactive|speculative|purgeable)/ { v = \$NF; sub(/\\./, \"\", v); n += v } END { if (ps) printf \"MemAvailable: %d kB\\n\", n * ps / 1024 }"
sysctl -n vm.swapusage 2>/dev/null | awk "{ t = \$3; f = \$9; sub(/M/, \"\", t); sub(/M/, \"\", f); printf \"SwapTotal: %d kB\\nSwapFree: %d kB\\n\", t * 1024, f * 1024 }"
echo "===PSI==="
memory_pressure -Q 2>/dev/null | tail -n 1
echo "===PROCS==="
ps -A -m -o pid=,ppid=,stat=,rss=,ucomm=,args= 2>/dev/null | head -n 16
echo "===BUILDS==="
ps -A -o pid=,ppid=,stat=,rss=,ucomm=,args= 2>/dev/null | awk "\$5 ~ /^(cargo|rustc|cc|clang|ld|rust-lld|swift-frontend|xcodebuild)$/ { print }"
echo "===OOM==="
true
'"#;

const WINDOWS_DIAGNOSE_SCRIPT: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$os = Get-CimInstance Win32_OperatingSystem
$cpu = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'"
'===LOAD==='
if ($cpu) { 'CPUPCT=' + $cpu.PercentProcessorTime }
'CPUS=' + [Environment]::ProcessorCount
'===MEM==='
'MemTotal: ' + $os.TotalVisibleMemorySize + ' kB'
'MemAvailable: ' + $os.FreePhysicalMemory + ' kB'
'SwapTotal: ' + $os.SizeStoredInPagingFiles + ' kB'
'SwapFree: ' + $os.FreeSpaceInPagingFiles + ' kB'
'===PSI==='
'commit free ' + [int]($os.FreeVirtualMemory / 1024) + ' MiB of ' + [int]($os.TotalVirtualMemorySize / 1024) + ' MiB'
'===PROCS==='
Get-Process | Sort-Object WorkingSet64 -Descending | Select-Object -First 15 | ForEach-Object { '{0} 0 R {1} {2} {3}' -f $_.Id, [int64]($_.WorkingSet64 / 1024), ($_.ProcessName -replace '\s', '_'), $_.Path }
'===BUILDS==='
Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(cargo|rustc|link|cl|msbuild|lld-link|rust-lld)\.exe$' } | ForEach-Object { '{0} {1} R {2} {3} {4}' -f $_.ProcessId, $_.ParentProcessId, [int64]($_.WorkingSetSize / 1024), ($_.Name -replace '\.exe$', ''), $_.CommandLine }
'===OOM==='
Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Resource-Exhaustion-Detector'; Id = 2004 } -MaxEvents 5 | ForEach-Object { '{0:u} {1}' -f $_.TimeCreated, (($_.Message -split "`n")[0]).Trim() }
exit 0
"#;

/// A command line that runs `script` in Windows PowerShell whether the
/// account's SSH shell is cmd or PowerShell.
fn powershell_command(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64(&utf16)
    )
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Where the updater builds, under the repository (`update::build`).
const UPDATE_TREE: &str = "target/update";

/// Whether a command line looks like a build that Computer Link's updater
/// started. Diagnostics use it to label processes. It sees only the command
/// line, so `relieve` decides again on the device, where it can also read a
/// process's working directory.
pub(crate) fn is_computer_link_update_build(comm: &str, args: &str) -> bool {
    let comm = comm.trim().to_ascii_lowercase();
    let comm = comm.strip_suffix(".exe").unwrap_or(&comm);
    if !matches!(
        comm,
        "cargo"
            | "rustc"
            | "cc"
            | "cc1"
            | "cc1plus"
            | "ld"
            | "lld"
            | "ld.lld"
            | "rust-lld"
            | "collect2"
            | "link"
    ) {
        return false;
    }
    let args = args.replace('\\', "/");
    if args.contains(&format!("/{UPDATE_TREE}/src/"))
        || args.contains(&format!("/{UPDATE_TREE}/build/"))
    {
        return true;
    }
    // The updater's cargo runs inside its source tree, so its command line
    // holds no path. This is the command `update::cargo_build_args` builds.
    comm == "cargo"
        && args.contains("--profile release-update")
        && args.contains(&format!("--bin {}", crate::PROGRAM))
}

pub(crate) fn parse_diagnostics(stdout: &str) -> HostDiagnostics {
    let mut diag = HostDiagnostics::default();
    let mut section = "";
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.starts_with("===") && line.ends_with("===") {
            section = line;
            continue;
        }
        if line.is_empty() {
            continue;
        }
        match section {
            "===LOAD===" => {
                if let Some(rest) = line.strip_prefix("CPUS=") {
                    diag.cpus = rest.trim().parse().ok();
                } else if let Some(rest) = line.strip_prefix("CPUPCT=") {
                    diag.cpu_percent = rest.trim().parse().ok();
                } else {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3 {
                        diag.load_1m = parts[0].parse().ok();
                        diag.load_5m = parts[1].parse().ok();
                        diag.load_15m = parts[2].parse().ok();
                    }
                }
            }
            "===MEM===" => {
                let mut parts = line.split_whitespace();
                let Some(key) = parts.next() else { continue };
                let Some(kib) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
                    continue;
                };
                let mib = kib / 1024;
                match key {
                    "MemTotal:" => diag.mem_total_mib = Some(mib),
                    "MemAvailable:" => diag.mem_available_mib = Some(mib),
                    "SwapTotal:" => diag.swap_total_mib = Some(mib),
                    "SwapFree:" => diag.swap_free_mib = Some(mib),
                    _ => {}
                }
            }
            "===PSI===" => diag.memory_pressure.push(line.to_owned()),
            "===PROCS===" => {
                if let Some(entry) = parse_ps_line(line) {
                    diag.largest_processes.push(entry);
                }
            }
            "===BUILDS===" => {
                if let Some(entry) = parse_ps_line(line) {
                    diag.competing_builds.push(entry);
                }
            }
            "===OOM===" => diag.recent_oom_kills.push(line.to_owned()),
            _ => {}
        }
    }
    diag
}

fn parse_ps_line(line: &str) -> Option<ProcessEntry> {
    let mut parts = line.split_whitespace();
    let pid: u32 = parts.next()?.parse().ok()?;
    let ppid: u32 = parts.next()?.parse().ok()?;
    let state = parts.next()?.to_owned();
    let rss_kib: u64 = parts.next()?.parse().ok()?;
    let comm = parts.next()?.to_owned();
    let rest: Vec<&str> = parts.collect();
    let args = rest.join(" ");
    let computer_link_updater = is_computer_link_update_build(&comm, &args);
    Some(ProcessEntry {
        pid,
        ppid,
        state,
        rss_mib: rss_kib / 1024,
        comm,
        args,
        computer_link_updater,
    })
}

/// A device and every way to reach its SSH server.
struct Target {
    name: String,
    os: RemoteOs,
    port: u16,
    identity: SshIdentity,
    user: Option<String>,
    routes: Vec<CandidateRoute>,
}

async fn resolve_target(device: &str, user: Option<String>, port: Option<u16>) -> Result<Target> {
    if let Some(u) = &user {
        ssh::check_user(u)?;
    }
    let (name, os, tailscale_ip) = ssh::resolve_device_meta(device, Route::Auto).await?;
    let identity = ssh::resolve_ssh_identity(&name, tailscale_ip).await;
    let port = port.or(identity.configured_port).unwrap_or(22);
    let user = match user {
        Some(u) => Some(u),
        None => settings::ssh_user(&name),
    };
    if let Some(u) = &user {
        ssh::check_user(u)?;
    }
    let routes = gather_candidate_routes(&name, device, tailscale_ip);
    ensure!(
        !routes.is_empty(),
        "no direct cable, LAN, or Tailscale addresses found for `{name}`"
    );
    Ok(Target {
        name,
        os: RemoteOs::from_name(&os),
        port,
        identity,
        user,
        routes,
    })
}

/// What a remote command printed, and how it ended.
#[derive(Debug)]
struct SshRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// How every route answered, and the command's output from the first one
/// that let us in.
struct Reach {
    routes: Vec<RouteAttempt>,
    working: Option<(usize, SshRun)>,
    timed_out: bool,
}

/// Tries one route: a TCP connection that waits for the SSH banner, then,
/// only if the banner came, a single `ssh` that runs `command`.
async fn try_route(
    target: &Target,
    route: &CandidateRoute,
    command: &str,
    banner_timeout: Duration,
    deadline: Instant,
) -> Result<(RouteState, Option<String>, Option<SshRun>)> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let addr = SocketAddr::new(route.address, target.port);
    match probe_ssh_banner(
        addr,
        TCP_CONNECT_CAP.min(remaining),
        banner_timeout.min(remaining),
    )
    .await
    {
        BannerProbe::Unreachable(detail) => Ok((RouteState::Unreachable, Some(detail), None)),
        BannerProbe::AcceptingTcpNoAnswer(detail) => {
            Ok((RouteState::AcceptingTcpNoAnswer, Some(detail), None))
        }
        BannerProbe::Banner(_) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slow = || {
                Ok((
                    RouteState::AcceptingTcpNoAnswer,
                    Some("sent an SSH banner, but signing in did not finish in time".to_owned()),
                    None,
                ))
            };
            if remaining.is_zero() {
                return slow();
            }
            let mut ssh = build_recovery_ssh(
                route.address,
                target.port,
                &target.identity,
                target.user.as_deref(),
                banner_timeout.min(remaining).as_secs().max(1),
                command,
            );
            let Ok(output) = tokio::time::timeout(remaining, ssh.output()).await else {
                return slow();
            };
            let output = output.context("could not start ssh. Install the OpenSSH client")?;
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let (state, detail) = classify_ssh_exit(output.status.code(), &stderr);
            let run = (state == RouteState::Working).then(|| SshRun {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr,
            });
            Ok((state, detail, run))
        }
    }
}

/// Runs `command` over the first route that lets us in: direct cable, then
/// other LAN addresses, then Tailscale. It makes one connection at a time,
/// because parallel attempts add load to a computer that is already starved.
/// While some route accepts TCP without answering, it waits and goes round
/// again until `deadline`.
async fn reach(
    target: &Target,
    command: &str,
    banner_timeout: Duration,
    deadline: Instant,
) -> Result<Reach> {
    let mut routes: Vec<RouteAttempt> = target.routes.iter().map(RouteAttempt::not_tried).collect();
    loop {
        let mut overloaded = false;
        for (index, route) in target.routes.iter().enumerate() {
            // A refused login stays refused, so it isn't asked twice.
            if routes[index].state == RouteState::LoginRefused {
                continue;
            }
            if Instant::now() >= deadline {
                return Ok(Reach {
                    routes,
                    working: None,
                    timed_out: true,
                });
            }
            let started = Instant::now();
            let (state, detail, run) =
                try_route(target, route, command, banner_timeout, deadline).await?;
            routes[index].record(state, started, detail);
            if let Some(run) = run {
                return Ok(Reach {
                    routes,
                    working: Some((index, run)),
                    timed_out: false,
                });
            }
            overloaded |= state == RouteState::AcceptingTcpNoAnswer;
        }
        if !overloaded {
            return Ok(Reach {
                routes,
                working: None,
                timed_out: false,
            });
        }
        if deadline.saturating_duration_since(Instant::now()) <= RETRY_PAUSE {
            return Ok(Reach {
                routes,
                working: None,
                timed_out: true,
            });
        }
        tokio::time::sleep(RETRY_PAUSE).await;
    }
}

fn summarize(name: &str, routes: &[RouteAttempt]) -> String {
    let with = |state| routes.iter().find(|r| r.state == state);
    if let Some(route) = with(RouteState::Working) {
        format!(
            "{name} answers over {} ({})",
            route.kind.label(),
            route.address
        )
    } else if let Some(route) = with(RouteState::AcceptingTcpNoAnswer) {
        format!(
            "{name} is on and probably overloaded: {} accepts connections but SSH does not answer. \
             Try again with a longer total timeout",
            route.address
        )
    } else if let Some(route) = with(RouteState::LoginRefused) {
        format!(
            "{name} is reachable at {} but refused the SSH login",
            route.address
        )
    } else {
        format!("{name} is unreachable on every route")
    }
}

/// Describes why no route let us in, for `relieve` and `resume`.
fn no_route_error(name: &str, reach: &Reach) -> anyhow::Error {
    let routes: Vec<String> = reach
        .routes
        .iter()
        .map(|r| format!("{} {}: {}", r.kind.label(), r.address, r.description))
        .collect();
    anyhow::anyhow!("{} ({})", summarize(name, &reach.routes), routes.join("; "))
}

/// Read-only: which routes reach the device, and how loaded it is.
pub async fn diagnose_device(
    device: &str,
    user: Option<String>,
    port: Option<u16>,
    banner_timeout: Duration,
    total_timeout: Duration,
) -> Result<DiagnoseReport> {
    let target = resolve_target(device, user, port).await?;
    let deadline = Instant::now() + total_timeout;
    let mut reach = reach(
        &target,
        &target.os.diagnose_command(),
        banner_timeout,
        deadline,
    )
    .await?;
    let mut diagnostics = None;
    let mut working_route = None;
    if let Some((index, run)) = reach.working.take() {
        if run.code == Some(0) {
            diagnostics = Some(parse_diagnostics(&run.stdout));
        } else {
            reach.routes[index].detail = Some(format!(
                "signed in, but the diagnostics command failed ({}): {}",
                run.code
                    .map_or("no exit code".to_owned(), |code| format!("exit {code}")),
                run.stderr.trim()
            ));
        }
        working_route = Some(reach.routes[index].clone());
    }
    Ok(DiagnoseReport {
        summary: summarize(&target.name, &reach.routes),
        device: target.name,
        port: target.port,
        timed_out: reach.timed_out,
        working_route,
        routes: reach.routes,
        diagnostics,
    })
}

/// The shell lines, shared by pausing and resuming, that decide whether the
/// process in `$pid`, `$comm` and `$args` is a build Computer Link's updater
/// started, and set `$own`. A build tool counts when its command line names
/// the updater's tree, which is where the updater points `CARGO_TARGET_DIR`.
/// The updater's `cargo` names no path, so it counts when its working
/// directory is the updater's source tree.
const OWN_BUILD_CHECK: &str = r#"  case "$comm" in
    cargo|rustc|cc|cc1|cc1plus|ld|lld|ld.lld|rust-lld|collect2) ;;
    *) continue ;;
  esac
  own=0
  case "$args" in
    *"/$MARK/build/"*|*"/$MARK/src/"*) own=1 ;;
  esac
  if [ "$own" = 0 ] && [ "$comm" = cargo ]; then
    cwd=$(readlink "/proc/$pid/cwd" 2>/dev/null || lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n "s/^n//p")
    case "$cwd" in
      *"/$MARK/src") own=1 ;;
    esac
  fi"#;

/// The command that pauses (`SIGSTOP`) the updater's own builds and nothing
/// else. Before each signal it reads the process's name again and notes its
/// start time. A waiter that outlives the SSH session then sends `SIGCONT`
/// after `resume_after_secs`, and only if that PID still started at the same
/// moment, so a reused PID is never signalled. `tree` is [`UPDATE_TREE`]
/// outside tests.
pub(crate) fn build_relieve_script(resume_after_secs: u64, tree: &str) -> String {
    format!(
        r#"sh -c '
MARK="{tree}"
RESUME_AFTER={resume_after_secs}
ps -A -o pid=,ucomm=,args= 2>/dev/null | while read -r pid comm args; do
{OWN_BUILD_CHECK}
  if [ "$own" = 0 ]; then
    printf "SKIPPED %s %s %s\n" "$pid" "$comm" "$args"
    continue
  fi
  started=$(ps -o lstart= -p "$pid" 2>/dev/null)
  live=$(ps -o ucomm= -p "$pid" 2>/dev/null | tr -d " ")
  if [ -n "$started" ] && [ "$live" = "$comm" ] && kill -STOP "$pid" 2>/dev/null; then
    ( trap "" HUP; sleep "$RESUME_AFTER"; [ "$(ps -o lstart= -p "$pid" 2>/dev/null)" = "$started" ] && kill -CONT "$pid" ) >/dev/null 2>&1 </dev/null &
    printf "PAUSED %s %s %s\n" "$pid" "$comm" "$args"
  fi
done
'"#
    )
}

/// The command that resumes (`SIGCONT`) the updater's builds that are
/// stopped, before their automatic resume.
pub(crate) fn build_resume_script(tree: &str) -> String {
    format!(
        r#"sh -c '
MARK="{tree}"
ps -A -o pid=,stat=,ucomm=,args= 2>/dev/null | while read -r pid stat comm args; do
  case "$stat" in
    T*) ;;
    *) continue ;;
  esac
{OWN_BUILD_CHECK}
  [ "$own" = 1 ] || continue
  live=$(ps -o ucomm= -p "$pid" 2>/dev/null | tr -d " ")
  if [ "$live" = "$comm" ] && kill -CONT "$pid" 2>/dev/null; then
    printf "RESUMED %s %s %s\n" "$pid" "$comm" "$args"
  fi
done
'"#
    )
}

fn parse_action_lines(stdout: &str, tag: &str) -> Vec<PausedProcess> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix(tag) else {
            continue;
        };
        let mut parts = rest.trim().splitn(3, ' ');
        let Some(pid) = parts.next().and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        let Some(comm) = parts.next() else { continue };
        let args = parts.next().unwrap_or("").trim().to_owned();
        out.push(PausedProcess {
            pid,
            comm: comm.to_owned(),
            args,
        });
    }
    out
}

/// Pausing uses POSIX stop signals, which Windows doesn't have.
fn ensure_can_pause(os: RemoteOs, name: &str) -> Result<()> {
    ensure!(
        os != RemoteOs::Windows,
        "{name} runs Windows, where builds can't be paused this way. `relieve` and `resume` work \
         on Linux and macOS devices"
    );
    Ok(())
}

/// Runs a pause or resume command on the device and returns its route and
/// output.
async fn signal_builds(
    target: &Target,
    command: &str,
    banner_timeout: Duration,
    total_timeout: Duration,
) -> Result<(RouteAttempt, String)> {
    let reach = reach(
        target,
        command,
        banner_timeout,
        Instant::now() + total_timeout,
    )
    .await?;
    let Some((index, run)) = &reach.working else {
        return Err(no_route_error(&target.name, &reach));
    };
    let route = reach.routes[*index].clone();
    ensure!(
        run.code == Some(0),
        "the command failed on {} over {}: {}",
        target.name,
        route.address,
        run.stderr.trim()
    );
    Ok((route, run.stdout.clone()))
}

pub async fn relieve_device(
    device: &str,
    user: Option<String>,
    port: Option<u16>,
    banner_timeout: Duration,
    total_timeout: Duration,
    resume_after_secs: u64,
) -> Result<RelieveReport> {
    validate_resume_after(resume_after_secs)?;
    let target = resolve_target(device, user, port).await?;
    ensure_can_pause(target.os, &target.name)?;
    let script = build_relieve_script(resume_after_secs, UPDATE_TREE);
    let (route, stdout) = signal_builds(&target, &script, banner_timeout, total_timeout).await?;
    let paused = parse_action_lines(&stdout, "PAUSED ");
    let skipped = parse_action_lines(&stdout, "SKIPPED ");
    let note = if paused.is_empty() {
        "No build started by Computer Link's updater is running, so nothing was paused.".to_owned()
    } else {
        format!(
            "Paused {} process(es) of Computer Link's update build. They resume by themselves in \
             {resume_after_secs} s.",
            paused.len()
        )
    };
    Ok(RelieveReport {
        device: target.name,
        route,
        paused,
        skipped,
        auto_resume_after_seconds: resume_after_secs,
        note,
    })
}

pub async fn resume_device(
    device: &str,
    user: Option<String>,
    port: Option<u16>,
    banner_timeout: Duration,
    total_timeout: Duration,
) -> Result<ResumeReport> {
    let target = resolve_target(device, user, port).await?;
    ensure_can_pause(target.os, &target.name)?;
    let script = build_resume_script(UPDATE_TREE);
    let (route, stdout) = signal_builds(&target, &script, banner_timeout, total_timeout).await?;
    let resumed = parse_action_lines(&stdout, "RESUMED ");
    let note = if resumed.is_empty() {
        "No paused build of Computer Link's updater was found.".to_owned()
    } else {
        format!(
            "Resumed {} process(es) of Computer Link's update build.",
            resumed.len()
        )
    };
    Ok(ResumeReport {
        device: target.name,
        route,
        resumed,
        note,
    })
}

fn jobs_dir() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("recover-jobs"))
}

fn job_path(dir: &Path, job_id: &str) -> Result<PathBuf> {
    ensure!(
        !job_id.is_empty()
            && job_id.len() <= 64
            && job_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "invalid job_id `{job_id}`"
    );
    Ok(dir.join(format!("{job_id}.json")))
}

fn save_job_in(dir: &Path, job: &RecoverJob) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = job_path(dir, &job.job_id)?;
    settings::atomic_write(&path, |file| {
        serde_json::to_writer_pretty(file, job)?;
        Ok(())
    })
}

fn load_job_in(dir: &Path, job_id: &str, now_unix: u64) -> Result<RecoverJob> {
    let path = job_path(dir, job_id)?;
    let bytes = std::fs::read(&path).with_context(|| format!("unknown recovery job `{job_id}`"))?;
    let mut job: RecoverJob = serde_json::from_slice(&bytes)?;
    // The job's process ended without writing a result, for example because
    // the agent that started it closed.
    if job.status == "running"
        && now_unix > job.started_unix + job.total_timeout_seconds + JOB_GRACE_SECS
    {
        job.status = "abandoned".to_owned();
        job.error = Some("the process running this job ended before it finished".to_owned());
    }
    Ok(job)
}

fn save_job(job: &RecoverJob) -> Result<()> {
    save_job_in(&jobs_dir()?, job)
}

pub fn load_job(job_id: &str) -> Result<RecoverJob> {
    load_job_in(&jobs_dir()?, job_id, unix_now())
}

/// Removes job records older than a day, so the folder doesn't grow.
fn prune_jobs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > JOB_KEEP);
        if old && entry.path().extension().is_some_and(|ext| ext == "json") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Records a new running job.
fn new_job(device: &str, banner_timeout: u64, total_timeout: u64) -> Result<RecoverJob> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let job = RecoverJob {
        job_id: format!("rec-{}-{:x}", std::process::id(), nanos),
        device: device.to_owned(),
        status: "running".to_owned(),
        started_unix: unix_now(),
        banner_timeout_seconds: banner_timeout,
        total_timeout_seconds: total_timeout,
        report: None,
        error: None,
    };
    let dir = jobs_dir()?;
    prune_jobs(&dir);
    save_job_in(&dir, &job)?;
    Ok(job)
}

async fn start_background_diagnose(
    device: &str,
    user: Option<String>,
    port: Option<u16>,
    banner_timeout: Duration,
    total_timeout: Duration,
) -> Result<RecoverJob> {
    let job = new_job(device, banner_timeout.as_secs(), total_timeout.as_secs())?;
    let job_id = job.job_id.clone();
    let device_owned = device.to_owned();
    tokio::spawn(async move {
        let _ = run_background_job_file(
            &job_id,
            &device_owned,
            user,
            port,
            banner_timeout.as_secs(),
            total_timeout.as_secs(),
        )
        .await;
    });
    Ok(job)
}

fn spawn_detached_cli_diagnose(
    device: &str,
    user: Option<&str>,
    port: Option<u16>,
    banner_timeout: u64,
    total_timeout: u64,
) -> Result<RecoverJob> {
    let job = new_job(device, banner_timeout, total_timeout)?;
    let exe = std::env::current_exe().context("cannot find computer-link executable")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "recover-job",
        "--job-id",
        &job.job_id,
        "--banner-timeout",
        &banner_timeout.to_string(),
        "--total-timeout",
        &total_timeout.to_string(),
    ]);
    if let Some(u) = user {
        cmd.args(["--user", u]);
    }
    if let Some(p) = port {
        cmd.args(["--port", &p.to_string()]);
    }
    cmd.arg(device)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::launcher::detach(&mut cmd);
    cmd.spawn()
        .context("could not start background recover job")?;
    Ok(job)
}

fn print_diagnose_report(report: &DiagnoseReport) {
    fn mib(value: Option<u64>) -> String {
        value.map_or("?".to_owned(), |v| format!("{v} MiB"))
    }
    println!("{}", report.summary);
    if report.timed_out {
        println!("The time limit ran out before a route let us in.");
    }
    for r in &report.routes {
        let tries = match r.attempts {
            0 => String::new(),
            1 => format!(", {} ms", r.elapsed_ms),
            n => format!(", {n} tries, last {} ms", r.elapsed_ms),
        };
        println!(
            "  {:<12} {:<15} {}{tries}{}",
            r.kind.label(),
            r.address,
            r.description,
            r.detail
                .as_deref()
                .map(|d| format!(" [{d}]"))
                .unwrap_or_default()
        );
    }
    let Some(diag) = &report.diagnostics else {
        return;
    };
    let cpus = diag.cpus.map_or(String::new(), |n| format!(" on {n} CPUs"));
    match (diag.load_1m, diag.cpu_percent) {
        (Some(load), _) => println!(
            "Load {load:.2} {:.2} {:.2}{cpus}",
            diag.load_5m.unwrap_or_default(),
            diag.load_15m.unwrap_or_default()
        ),
        (None, Some(percent)) => println!("CPU {percent}%{cpus}"),
        (None, None) => {}
    }
    println!(
        "Memory {} available of {}   swap {} free of {}",
        mib(diag.mem_available_mib),
        mib(diag.mem_total_mib),
        mib(diag.swap_free_mib),
        mib(diag.swap_total_mib)
    );
    for line in &diag.memory_pressure {
        println!("Memory pressure: {line}");
    }
    let processes = |title: &str, list: &[ProcessEntry]| {
        if list.is_empty() {
            return;
        }
        println!("{title}:");
        for p in list {
            let args: String = p.args.chars().take(110).collect();
            println!(
                "  pid {:<7} {:>6} MiB  {}{}  {args}",
                p.pid,
                p.rss_mib,
                p.comm,
                if p.computer_link_updater {
                    " (Computer Link update)"
                } else {
                    ""
                }
            );
        }
    };
    processes("Largest processes", &diag.largest_processes);
    processes("Builds running", &diag.competing_builds);
    if !diag.recent_oom_kills.is_empty() {
        println!("Recent out-of-memory kills:");
        for line in &diag.recent_oom_kills {
            println!("  {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn target(routes: Vec<CandidateRoute>, port: u16) -> Target {
        Target {
            name: "box".into(),
            os: RemoteOs::Linux,
            port,
            identity: SshIdentity {
                ssh_host: "box".into(),
                host_key_alias: None,
                configured_port: None,
            },
            user: None,
            routes,
        }
    }

    /// A listener that accepts connections and never says anything, the way
    /// a starved computer's SSH port behaves.
    async fn silent_listener() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        (addr, task)
    }

    #[test]
    fn route_ordering_prefers_direct_cable_then_other_lan_then_tailscale() {
        let local = vec![
            (
                "192.168.1.5".parse::<Ipv4Addr>().unwrap(),
                24,
                Some(traffic::Medium::WiFi),
            ),
            (
                "10.77.0.2".parse::<Ipv4Addr>().unwrap(),
                30,
                Some(traffic::Medium::Ethernet),
            ),
        ];
        let saved = vec![
            "192.168.1.9".parse::<Ipv4Addr>().unwrap(),
            "10.77.0.1".parse::<Ipv4Addr>().unwrap(),
        ];
        let ts: IpAddr = "100.86.235.83".parse().unwrap();
        let ordered = order_candidate_routes(&local, &saved, Some(ts));
        assert_eq!(
            ordered,
            vec![
                CandidateRoute {
                    kind: RouteKind::DirectCable,
                    address: "10.77.0.1".parse().unwrap(),
                },
                CandidateRoute {
                    kind: RouteKind::Lan,
                    address: "192.168.1.9".parse().unwrap(),
                },
                CandidateRoute {
                    kind: RouteKind::Tailscale,
                    address: ts,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_port_that_accepts_tcp_without_a_banner_is_overloaded_not_offline() {
        let (addr, task) = silent_listener().await;
        let started = Instant::now();
        let probe =
            probe_ssh_banner(addr, Duration::from_secs(1), Duration::from_millis(200)).await;
        task.abort();
        assert!(matches!(probe, BannerProbe::AcceptingTcpNoAnswer(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
        let described = RouteState::AcceptingTcpNoAnswer.description();
        assert!(described.contains("probably overloaded"), "{described}");
        assert!(!described.contains("offline"), "{described}");
    }

    #[tokio::test]
    async fn a_banner_and_a_closed_port_are_told_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.write_all(b"SSH-2.0-OpenSSH_9.6\r\n").await;
        });
        let probe = probe_ssh_banner(addr, Duration::from_secs(1), Duration::from_secs(1)).await;
        let _ = responder.await;
        assert_eq!(probe, BannerProbe::Banner("SSH-2.0-OpenSSH_9.6".into()));

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let probe = probe_ssh_banner(
            closed_addr,
            Duration::from_secs(3),
            Duration::from_millis(400),
        )
        .await;
        assert!(matches!(probe, BannerProbe::Unreachable(_)), "{probe:?}");
    }

    #[test]
    fn ssh_exits_separate_a_refused_login_from_an_overloaded_or_working_route() {
        let refused = "wong2014@10.77.0.1: Permission denied (publickey,password).";
        assert_eq!(
            classify_ssh_exit(Some(255), refused).0,
            RouteState::LoginRefused
        );
        assert_eq!(
            classify_ssh_exit(Some(255), "Host key verification failed.").0,
            RouteState::LoginRefused
        );
        assert_eq!(
            classify_ssh_exit(Some(255), "Connection timed out during banner exchange").0,
            RouteState::AcceptingTcpNoAnswer
        );
        // The remote command's own failure still proves the login worked.
        assert_eq!(
            classify_ssh_exit(Some(127), "sh: not found"),
            (RouteState::Working, None)
        );
        assert_eq!(classify_ssh_exit(Some(0), ""), (RouteState::Working, None));
    }

    #[tokio::test]
    async fn the_total_time_limit_ends_a_patient_wait_and_reports_every_route() {
        let (silent, task) = silent_listener().await;
        // Nothing listens on this loopback address at the same port.
        let dead: IpAddr = "127.0.0.2".parse().unwrap();
        let target = target(
            vec![
                CandidateRoute {
                    kind: RouteKind::DirectCable,
                    address: dead,
                },
                CandidateRoute {
                    kind: RouteKind::Lan,
                    address: silent.ip(),
                },
            ],
            silent.port(),
        );
        let started = Instant::now();
        let reach = reach(
            &target,
            "true",
            Duration::from_secs(60),
            Instant::now() + Duration::from_secs(4),
        )
        .await
        .unwrap();
        task.abort();

        assert!(reach.timed_out);
        assert!(reach.working.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "kept waiting past the total time limit"
        );
        assert_eq!(reach.routes[0].state, RouteState::Unreachable);
        assert_eq!(reach.routes[1].state, RouteState::AcceptingTcpNoAnswer);
        assert_eq!(reach.routes[1].attempts, 1);
        let summary = summarize("box", &reach.routes);
        assert!(summary.contains("probably overloaded"), "{summary}");
        assert!(!summary.contains("offline"), "{summary}");
    }

    #[tokio::test]
    async fn unreachable_routes_end_at_once_without_waiting_for_the_time_limit() {
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let target = target(
            vec![CandidateRoute {
                kind: RouteKind::Tailscale,
                address: addr.ip(),
            }],
            addr.port(),
        );
        let started = Instant::now();
        let reach = reach(
            &target,
            "true",
            Duration::from_secs(60),
            Instant::now() + Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(!reach.timed_out);
        assert_eq!(reach.routes[0].state, RouteState::Unreachable);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(summarize("box", &reach.routes).contains("unreachable on every route"));
    }

    #[test]
    fn only_the_updaters_own_builds_are_labelled() {
        assert!(is_computer_link_update_build(
            "cargo",
            "cargo build --profile release-update --locked --bin computer-link"
        ));
        assert!(is_computer_link_update_build(
            "rustc",
            "rustc --crate-name computer_link src/lib.rs --out-dir /home/u/repo/target/update/build/release-update/deps"
        ));

        // A build someone else started, even of the same crate, is not ours.
        assert!(!is_computer_link_update_build(
            "cargo",
            "cargo build --release -j 4"
        ));
        assert!(!is_computer_link_update_build(
            "rustc",
            "rustc --crate-name computer_link src/lib.rs --out-dir /home/u/repo/target/release/deps"
        ));
        assert!(!is_computer_link_update_build(
            "rustc",
            "rustc --crate-name other --cfg release-update --bin computer-link"
        ));
        assert!(!is_computer_link_update_build(
            "blender",
            "blender --background /home/u/repo/target/update/build/scene.blend"
        ));
        assert!(!is_computer_link_update_build(
            "sshd",
            "sshd: wong2014@pts/0"
        ));
        assert!(!is_computer_link_update_build(
            "python3",
            "python3 /home/u/repo/target/update/src/helper.py"
        ));
    }

    #[test]
    fn pausing_only_stops_and_continues_and_always_schedules_the_resume() {
        let script = build_relieve_script(120, UPDATE_TREE);
        assert!(script.contains("RESUME_AFTER=120"), "{script}");
        assert!(script.contains(r#"MARK="target/update""#), "{script}");
        assert!(
            script.contains(r#"sleep "$RESUME_AFTER""#) && script.contains("kill -CONT"),
            "{script}"
        );
        // The resume is tied to the start time read before the pause.
        assert!(script.contains("lstart="), "{script}");
        for script in [script, build_resume_script(UPDATE_TREE)] {
            let signals: Vec<&str> = script
                .match_indices("kill ")
                .map(|(at, _)| &script[at..at + 10])
                .collect();
            assert!(!signals.is_empty());
            for signal in signals {
                assert!(
                    signal == "kill -STOP" || signal == "kill -CONT",
                    "unexpected `{signal}`"
                );
            }
            for banned in [
                "pkill", "killall", "swapon", "swapoff", "sysctl", "sudo", "rm ",
            ] {
                assert!(!script.contains(banned), "script contains `{banned}`");
            }
        }
        assert!(validate_resume_after(MIN_RESUME_AFTER_SECS - 1).is_err());
        assert!(validate_resume_after(MAX_RESUME_AFTER_SECS + 1).is_err());
        assert!(validate_resume_after(DEFAULT_RESUME_AFTER_SECS).is_ok());
        assert!(ensure_can_pause(RemoteOs::Windows, "room-pc").is_err());
        assert!(ensure_can_pause(RemoteOs::Linux, "box").is_ok());
    }

    /// Runs the real pause and resume commands against stand-in processes in
    /// a private tree, so no build on this computer is touched.
    #[cfg(unix)]
    #[test]
    fn pausing_stops_only_the_marked_build_and_resumes_it_by_itself() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command as Std;

        fn state(pid: u32) -> String {
            let out = Std::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }
        fn run(script: &str) -> String {
            // The scripts are written as one remote command line.
            let out = Std::new("sh").args(["-c", script]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = Std::new("kill")
                    .args(["-CONT", &self.0.id().to_string()])
                    .status();
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = tempfile::tempdir()?;
        let tree = format!("target/update-test-{}", std::process::id());
        // A shell script named `rustc` shows up in `ps` under that name.
        let tool = dir.path().join("rustc");
        std::fs::write(&tool, "#!/bin/sh\nwhile :; do sleep 0.2; done\n")?;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))?;
        let ours = Kill(
            Std::new(&tool)
                .arg("--out-dir")
                .arg(format!("/x/{tree}/build/release-update/deps"))
                .spawn()?,
        );
        let theirs = Kill(
            Std::new(&tool)
                .arg("--out-dir")
                .arg(format!("/x/target/not-{}/release/deps", std::process::id()))
                .spawn()?,
        );
        std::thread::sleep(Duration::from_millis(300));

        let printed = run(&build_relieve_script(2, &tree));
        let paused = parse_action_lines(&printed, "PAUSED ");
        assert_eq!(
            paused.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [ours.0.id()],
            "{printed}"
        );
        assert!(
            parse_action_lines(&printed, "SKIPPED ")
                .iter()
                .any(|p| p.pid == theirs.0.id()),
            "{printed}"
        );
        assert!(state(ours.0.id()).starts_with('T'));
        assert!(!state(theirs.0.id()).starts_with('T'));

        // Nobody asks for the resume. It comes after the two seconds.
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!state(ours.0.id()).starts_with('T'), "never resumed");

        // An early resume continues a paused build and reports it.
        run(&build_relieve_script(600, &tree));
        assert!(state(ours.0.id()).starts_with('T'));
        let resumed = parse_action_lines(&run(&build_resume_script(&tree)), "RESUMED ");
        assert_eq!(
            resumed.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [ours.0.id()]
        );
        assert!(!state(ours.0.id()).starts_with('T'));
        Ok(())
    }

    #[test]
    fn diagnostics_from_one_session_are_parsed_for_linux_and_windows() {
        let linux = "\
===LOAD===
56.12 42.30 28.10 4/512 12345
CPUS=12
===MEM===
MemTotal:       15728640 kB
MemAvailable:     274432 kB
SwapTotal:             0 kB
SwapFree:              0 kB
===PSI===
some avg10=82.10 avg60=70.00 avg300=40.00 total=12345
full avg10=79.50 avg60=60.00 avg300=30.00 total=6789
===PROCS===
101 100 R 1945600 rustc rustc --crate-name computer_link src/lib.rs --out-dir /repo/target/update/build/release-update/deps
202 200 R 1900000 rustc rustc --crate-name computer_link src/lib.rs --out-dir /repo/target/release/deps
===BUILDS===
101 100 R 1945600 rustc rustc --crate-name computer_link src/lib.rs --out-dir /repo/target/update/build/release-update/deps
202 200 R 1900000 rustc rustc --crate-name computer_link src/lib.rs --out-dir /repo/target/release/deps
===OOM===
[Thu Dec 25 09:20:01 2026] Out of memory: Killed process 999 (node)
";
        let diag = parse_diagnostics(linux);
        assert_eq!(diag.load_1m, Some(56.12));
        assert_eq!(diag.cpus, Some(12));
        assert_eq!(diag.mem_total_mib, Some(15360));
        assert_eq!(diag.mem_available_mib, Some(268));
        assert_eq!(diag.swap_total_mib, Some(0));
        assert_eq!(diag.memory_pressure.len(), 2);
        assert_eq!(diag.largest_processes.len(), 2);
        assert_eq!(diag.competing_builds.len(), 2);
        assert!(diag.competing_builds[0].computer_link_updater);
        assert!(!diag.competing_builds[1].computer_link_updater);
        assert_eq!(diag.recent_oom_kills.len(), 1);

        let windows = "\
===LOAD===
CPUPCT=97
CPUS=16
===MEM===
MemTotal: 33400000 kB
MemAvailable: 4500000 kB
SwapTotal: 8388608 kB
SwapFree: 1048576 kB
===PSI===
commit free 4400 MiB of 40000 MiB
===PROCS===
4242 0 R 3145728 blender C:\\Program Files\\Blender\\blender.exe
===BUILDS===
777 600 R 2411724 rustc rustc.exe --crate-name computer_link --out-dir C:\\repo\\target\\update\\build\\release-update\\deps
===OOM===
";
        let diag = parse_diagnostics(windows);
        assert_eq!(diag.load_1m, None);
        assert_eq!(diag.cpu_percent, Some(97));
        assert_eq!(diag.mem_available_mib, Some(4394));
        assert_eq!(diag.swap_free_mib, Some(1024));
        assert_eq!(diag.largest_processes[0].rss_mib, 3072);
        assert!(diag.competing_builds[0].computer_link_updater);
    }

    #[test]
    fn each_system_gets_its_own_diagnostics_command() {
        assert_eq!(RemoteOs::from_name("windows"), RemoteOs::Windows);
        assert_eq!(RemoteOs::from_name("macOS"), RemoteOs::Mac);
        assert_eq!(RemoteOs::from_name("linux"), RemoteOs::Linux);
        assert!(
            RemoteOs::Linux
                .diagnose_command()
                .contains("/proc/pressure/memory")
        );
        assert!(RemoteOs::Mac.diagnose_command().contains("vm_stat"));
        let windows = RemoteOs::Windows.diagnose_command();
        assert!(windows.starts_with("powershell -NoProfile -NonInteractive -EncodedCommand "));
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        // Quotes would not survive the trip through ssh and a remote shell.
        assert!(!windows.contains('\'') && !windows.contains('"'));
    }

    #[test]
    fn a_job_is_saved_read_back_and_marked_abandoned_when_its_process_is_gone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let job = RecoverJob {
            job_id: "rec-test-1".into(),
            device: "wong2014-ms-7d14".into(),
            status: "running".into(),
            started_unix: 1000,
            banner_timeout_seconds: 15,
            total_timeout_seconds: 120,
            report: None,
            error: None,
        };
        save_job_in(dir.path(), &job)?;
        let loaded = load_job_in(dir.path(), "rec-test-1", 1100)?;
        assert_eq!(loaded.job_id, "rec-test-1");
        assert_eq!(loaded.status, "running");
        let late = load_job_in(dir.path(), "rec-test-1", 1000 + 120 + JOB_GRACE_SECS + 1)?;
        assert_eq!(late.status, "abandoned");
        assert!(late.error.is_some());
        assert!(job_path(dir.path(), "../escape").is_err());
        assert!(load_job_in(dir.path(), "rec-missing", 0).is_err());
        Ok(())
    }
}
