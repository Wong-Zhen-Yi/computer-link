//! Linked apps: programs this computer runs for the user's other computers.
//!
//! Another app on a viewer (such as Whisper flow) sends a payload with
//! `cl linked run`; the host looks the app up in its registry, runs the
//! registered command with the payload on stdin and sends back the exit code
//! and output (`Request::Linked`). The same registry records which local apps
//! may type into a focused viewer with `cl type` (`typing`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::lan::saved;
use crate::proto::{self, Hello, LinkedOutcome, Reply, Request};
use crate::settings::{atomic_write, data_dir};
use crate::{client, net, tailnet};

/// The exit code of `cl linked run` when no host can run the app
/// (`EX_UNAVAILABLE`), so callers can fall back to running it themselves.
pub const UNAVAILABLE: i32 = 69;

#[derive(clap::Subcommand)]
pub enum Command {
    /// List the online devices that run a linked app for this computer.
    Devices {
        /// The linked app's name, e.g. whisper-flow.
        #[arg(long)]
        app: String,
        /// Print a JSON array of {"name", "address", "os"}.
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Run a linked app on another device, with stdin as its input. Prints its
    /// output and exits with its exit code, or with 69 when no device can run it.
    Run {
        #[arg(long)]
        app: String,
        /// The device to use. Without it, the first online device that runs
        /// the app is used.
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Let your other devices run a program on this computer as a linked app.
    Register {
        #[arg(long)]
        app: String,
        /// Register it turned off, or turn off an app already registered.
        #[arg(long)]
        disable: bool,
        /// The program and its arguments, after `--`. Can be left out to turn
        /// an app already registered on or off.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// List the linked apps this computer runs, and the apps that may type
    /// into a focused viewer.
    List,
}

pub fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Devices { app, json, port } => {
            quiet();
            let hosts = tokio::runtime::Runtime::new()?.block_on(offering(&app, port))?;
            if json {
                println!("{}", serde_json::to_string(&hosts)?);
            } else if hosts.is_empty() {
                println!("No online device runs {app} for this computer.");
            } else {
                for h in hosts {
                    println!("{:<20} {:<8} {}", h.name, h.os, h.address);
                }
            }
            Ok(())
        }
        Command::Run { app, device, port } => {
            quiet();
            let mut payload = Vec::new();
            std::io::stdin()
                .read_to_end(&mut payload)
                .context("could not read stdin")?;
            let result = tokio::runtime::Runtime::new()?.block_on(run_remote(
                &app,
                device.as_deref(),
                port,
                payload,
            ));
            match result {
                Ok(outcome) => {
                    std::io::stdout().write_all(&outcome.stdout)?;
                    std::io::stdout().flush()?;
                    std::io::stderr().write_all(&outcome.stderr)?;
                    std::process::exit(outcome.code);
                }
                Err(e) => {
                    eprintln!("cl linked run: {e:#}");
                    std::process::exit(UNAVAILABLE);
                }
            }
        }
        Command::Register {
            app,
            disable,
            command,
        } => {
            ensure!(!app.trim().is_empty(), "the app needs a name");
            let path = Registry::path()?;
            Registry::update(&path, |r| match r.apps.get_mut(&app) {
                Some(existing) => {
                    if !command.is_empty() {
                        existing.command = command;
                    }
                    existing.enabled = !disable;
                    Ok(())
                }
                None if command.is_empty() => {
                    bail!("give the program to run after `--`, e.g. `-- /usr/bin/prog arg`")
                }
                None => {
                    r.apps.insert(
                        app.clone(),
                        App {
                            command,
                            enabled: !disable,
                        },
                    );
                    Ok(())
                }
            })??;
            let state = if disable { "off" } else { "on" };
            println!("Linked app {app} is {state} in {}", path.display());
            Ok(())
        }
        Command::List => {
            let registry = Registry::load_from(&Registry::path()?)?;
            if registry.apps.is_empty() {
                println!("This computer runs no linked apps.");
            }
            for (name, app) in &registry.apps {
                let state = if app.enabled { "on " } else { "off" };
                println!("app    {state} {name}: {}", app.command.join(" "));
            }
            for (name, allowed) in &registry.senders {
                let state = if *allowed { "on " } else { "off" };
                println!("sender {state} {name}");
            }
            Ok(())
        }
    }
}

/// Keeps progress messages out of output another program reads.
fn quiet() {
    if std::env::var_os("RUST_LOG").is_none() {
        log::set_max_level(log::LevelFilter::Error);
    }
}

/// An online device that runs a linked app, as `cl linked devices --json`
/// prints it.
#[derive(Debug, Serialize)]
pub struct Offering {
    pub name: String,
    pub address: String,
    pub os: String,
}

/// How long `offering` waits for each host's answer.
const PROBE_WAIT: Duration = Duration::from_secs(3);

/// The online devices whose hosts run `app`, sorted by name.
///
/// Only hosts Tailscale reports online are asked. A host reached through a
/// saved LAN pairing can't run linked apps (`Request::Linked` needs a
/// Tailscale identity), so asking it would only wait out its timeout.
pub async fn offering(app: &str, port: u16) -> Result<Vec<Offering>> {
    let status = match tailnet::status().await {
        Ok(status) => status,
        // As before, a viewer with saved LAN pairings lists no devices
        // instead of failing while Tailscale is down.
        Err(e) if !saved::saved_hosts().is_empty() => {
            log::warn!("{e:#}");
            return Ok(Vec::new());
        }
        Err(e) => return Err(e),
    };
    let endpoint = net::client()?;
    let probing = endpoint.clone();
    let offers = offering_from(&status, app, port, move |addr| {
        let endpoint = probing.clone();
        async move {
            match tokio::time::timeout(PROBE_WAIT, client::probe(&endpoint, addr, None)).await {
                Ok(Ok(probed)) => probed.linked,
                Ok(Err(e)) => {
                    log::debug!("{addr} is not hosting: {e:#}");
                    Vec::new()
                }
                Err(_) => Vec::new(),
            }
        }
    })
    .await;
    net::settle(&endpoint).await;
    Ok(offers)
}

/// Asks each online host of this user in `status`, through `probe`, which
/// linked apps it runs, and lists those that run `app`.
async fn offering_from<F, Fut>(
    status: &tailnet::Status,
    app: &str,
    port: u16,
    probe: F,
) -> Vec<Offering>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = Vec<String>> + Send + 'static,
{
    let mut hosts: Vec<_> = status
        .hosts()
        .filter(|n| n.online)
        .filter_map(|n| Some((n, n.ipv4()?)))
        .collect();
    hosts.sort_by(|(a, _), (b, _)| a.short_name().cmp(b.short_name()));
    let asks: Vec<_> = hosts
        .iter()
        .map(|(_, ip)| tokio::spawn(probe(SocketAddr::new(*ip, port))))
        .collect();
    let mut offers = Vec::new();
    for ((node, ip), ask) in hosts.into_iter().zip(asks) {
        if ask.await.is_ok_and(|apps| apps.iter().any(|a| a == app)) {
            offers.push(Offering {
                name: node.short_name().to_string(),
                address: ip.to_string(),
                os: node.os.clone(),
            });
        }
    }
    offers
}

/// Runs `app` on `device`, or on the first device that runs it.
async fn run_remote(
    app: &str,
    device: Option<&str>,
    port: u16,
    payload: Vec<u8>,
) -> Result<LinkedOutcome> {
    ensure!(
        payload.len() <= MAX_PAYLOAD,
        "the input is larger than {} MB",
        MAX_PAYLOAD >> 20
    );
    let addr = match device {
        Some(device) => client::resolve(device, port).await?.0,
        None => {
            let first = offering(app, port)
                .await?
                .into_iter()
                .next()
                .with_context(|| format!("no online device runs {app} for this computer"))?;
            SocketAddr::new(first.address.parse()?, port)
        }
    };
    request(addr, app, payload).await
}

/// Asks the host at `addr` to run `app` with `payload` on its stdin.
pub async fn request(addr: SocketAddr, app: &str, payload: Vec<u8>) -> Result<LinkedOutcome> {
    let endpoint = net::client()?;
    let conn = client::open(&endpoint, addr).await?;
    let result = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        let hello = Hello {
            version: proto::VERSION,
            request: Request::Linked {
                app: app.to_string(),
            },
        };
        proto::write_msg(&mut send, &hello).await?;
        // The payload follows the hello without waiting a round trip for the
        // host's answer. A host that refuses stops reading, which ends the
        // upload early; its answer says why.
        let upload = async {
            send.write_all(&payload).await?;
            send.finish()?;
            anyhow::Ok(())
        };
        tokio::pin!(upload);
        let mut uploaded = None;
        let reply = {
            let answer = tokio::time::timeout(Duration::from_secs(15), proto::read_msg(&mut recv));
            tokio::pin!(answer);
            loop {
                tokio::select! {
                    done = &mut upload, if uploaded.is_none() => uploaded = Some(done),
                    reply = &mut answer => break reply,
                }
            }
        };
        match reply.context("the host did not answer")?? {
            Some(Reply::Linked) => {}
            Some(Reply::Refused(why)) => bail!("the host refused: {why}"),
            Some(_) => bail!("the host sent an unexpected reply"),
            None => bail!("the host does not run linked apps; update Computer Link there"),
        }
        match uploaded {
            Some(done) => done,
            None => upload.await,
        }
        .context("could not send the input")?;
        let outcome: Result<LinkedOutcome, String> = tokio::time::timeout(
            RUN_TIMEOUT + Duration::from_secs(60),
            proto::read_large(&mut recv),
        )
        .await
        .context("the host did not finish in time")??;
        outcome.map_err(|e| anyhow::anyhow!("the host could not run {app}: {e}"))
    }
    .await;
    conn.close(0u32.into(), b"linked app done");
    net::settle(&endpoint).await;
    result
}

/// The registry's file name in Computer Link's data folder.
pub const FILE: &str = "linked-apps.json";
/// The largest payload a host accepts for one run.
pub const MAX_PAYLOAD: usize = 256 * 1024 * 1024;
/// How long a host lets a linked app run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How much of each output stream a host sends back. Both together, with the
/// message around them, stay under `proto::MAX_FRAME`.
const MAX_OUTPUT: usize = 7 * 1024 * 1024;

/// The apps this computer hosts and the local apps that may type into a
/// focused viewer.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub apps: BTreeMap<String, App>,
    /// Local apps that asked to type into a focused viewer, and whether they may.
    pub senders: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct App {
    /// The program and its arguments.
    pub command: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

fn enabled() -> bool {
    true
}

impl Registry {
    /// Where this account's registry lives.
    pub fn path() -> Result<PathBuf> {
        Ok(data_dir()?.join(FILE))
    }

    /// Reads the registry, or an empty one when there is none.
    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is not a valid linked-apps file", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// Reads this account's registry. An unreadable one counts as empty.
    pub fn load() -> Self {
        Self::path()
            .and_then(|p| Self::load_from(&p))
            .inspect_err(|e| log::warn!("{e:#}"))
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        atomic_write(path, |file| {
            serde_json::to_writer_pretty(file, self)?;
            Ok(())
        })
    }

    /// Changes the registry at `path` under a lock, so two programs changing
    /// it at once don't lose each other's change. Returns `change`'s result.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> T) -> Result<T> {
        let dir = path.parent().context("missing parent directory")?;
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("linked-apps.lock"))?;
        lock.lock()?;
        let mut registry = Self::load_from(path)?;
        let before = registry.clone();
        let result = change(&mut registry);
        if registry != before {
            registry.save_to(path)?;
        }
        Ok(result)
    }

    /// The names of the apps this computer runs for others, sorted.
    pub fn enabled_apps(&self) -> Vec<String> {
        self.apps
            .iter()
            .filter(|(_, app)| app.enabled && !app.command.is_empty())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The command registered for `app`, when it is registered and enabled.
    pub fn command(&self, app: &str) -> Result<&[String]> {
        match self.apps.get(app) {
            None => bail!("this computer has no linked app named `{app}`"),
            Some(a) if !a.enabled => bail!("the linked app `{app}` is turned off on this computer"),
            Some(a) if a.command.is_empty() => bail!("the linked app `{app}` has no command"),
            Some(a) => Ok(&a.command),
        }
    }

    /// Whether `sender` may type into a focused viewer. A sender seen for the
    /// first time is recorded as allowed.
    pub fn allow_sender(&mut self, sender: &str) -> bool {
        *self.senders.entry(sender.to_string()).or_insert(true)
    }
}

/// Runs `app` from `registry` with `payload` on its stdin.
pub async fn run(registry: &Registry, app: &str, payload: Vec<u8>) -> Result<LinkedOutcome> {
    let command = registry.command(app)?.to_vec();
    execute(&command, payload, RUN_TIMEOUT).await
}

/// Runs `command` with `payload` on its stdin, and collects its exit code and
/// output. Fails when it can't start or runs longer than `timeout`.
pub async fn execute(
    command: &[String],
    payload: Vec<u8>,
    timeout: Duration,
) -> Result<LinkedOutcome> {
    let (program, args) = command.split_first().context("empty command")?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start {program}"))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let feed = async move {
        // A program that exits without reading all of its input is fine.
        let _ = stdin.write_all(&payload).await;
        drop(stdin);
    };

    let (_, output) = tokio::time::timeout(timeout, async {
        tokio::join!(feed, child.wait_with_output())
    })
    .await
    .with_context(|| format!("{program} ran longer than {} s", timeout.as_secs()))?;
    let output = output?;
    Ok(LinkedOutcome {
        // A program killed by a signal has no exit code.
        code: output.status.code().unwrap_or(-1),
        stdout: truncate(output.stdout),
        stderr: truncate(output.stderr),
    })
}

fn truncate(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.truncate(MAX_OUTPUT);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that prints the input lines containing `x`, and exits 1
    /// when there are none.
    fn grep_x() -> Vec<String> {
        if cfg!(windows) {
            vec!["findstr".into(), "x".into()]
        } else {
            vec!["grep".into(), "x".into()]
        }
    }

    fn registry_with(enabled: bool) -> Registry {
        let mut registry = Registry::default();
        registry.apps.insert(
            "grep".into(),
            App {
                command: grep_x(),
                enabled,
            },
        );
        registry
    }

    #[test]
    fn registry_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(Registry::load_from(&path).unwrap(), Registry::default());

        let mut registry = registry_with(true);
        registry.senders.insert("Whisper flow".into(), true);
        registry.save_to(&path).unwrap();
        assert_eq!(Registry::load_from(&path).unwrap(), registry);

        // The documented shape, with `enabled` left out, reads as enabled.
        fs::write(
            &path,
            r#"{"apps":{"whisper-flow":{"command":["/abs/prog","arg"]}},"senders":{"Whisper flow":false}}"#,
        )
        .unwrap();
        let read = Registry::load_from(&path).unwrap();
        assert_eq!(read.enabled_apps(), ["whisper-flow"]);
        assert_eq!(read.apps["whisper-flow"].command, ["/abs/prog", "arg"]);
        assert!(!read.senders["Whisper flow"]);
    }

    #[test]
    fn update_records_new_senders_as_allowed_and_keeps_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert!(Registry::update(&path, |r| r.allow_sender("Whisper flow")).unwrap());
        Registry::update(&path, |r| r.senders.insert("Whisper flow".into(), false)).unwrap();
        assert!(!Registry::update(&path, |r| r.allow_sender("Whisper flow")).unwrap());
        assert!(!Registry::load_from(&path).unwrap().senders["Whisper flow"]);
    }

    #[tokio::test]
    async fn offering_asks_only_online_owned_hosts_and_lists_those_running_the_app() {
        let json = r#"{"BackendState":"Running","Self":{"HostName":"me","UserID":7,"TailscaleIPs":["100.86.235.1"],"Online":true},
            "Peer":{
              "a":{"HostName":"zeta","OS":"linux","UserID":7,"TailscaleIPs":["100.86.235.2"],"Online":true},
              "b":{"HostName":"alpha","OS":"windows","UserID":7,"TailscaleIPs":["100.86.235.3"],"Online":true},
              "c":{"HostName":"plain","OS":"linux","UserID":7,"TailscaleIPs":["100.86.235.4"],"Online":true},
              "d":{"HostName":"asleep","OS":"windows","UserID":7,"TailscaleIPs":["100.86.235.5"],"Online":false},
              "e":{"HostName":"server","OS":"linux","UserID":7,"Tags":["tag:server"],"TailscaleIPs":["100.86.235.6"],"Online":true},
              "f":{"HostName":"theirs","OS":"linux","UserID":8,"TailscaleIPs":["100.86.235.7"],"Online":true},
              "g":{"HostName":"pixel","OS":"android","UserID":7,"TailscaleIPs":["100.86.235.8"],"Online":true}}}"#;
        let status: crate::tailnet::Status = serde_json::from_str(json).unwrap();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = asked.clone();
        let offers = offering_from(&status, "whisper-flow", 47820, move |addr: SocketAddr| {
            record.lock().unwrap().push(addr);
            async move {
                match addr.ip().to_string().as_str() {
                    "100.86.235.2" | "100.86.235.3" => vec!["whisper-flow".to_string()],
                    "100.86.235.4" => vec!["something-else".to_string()],
                    _ => Vec::new(),
                }
            }
        })
        .await;

        let listed: Vec<_> = offers
            .iter()
            .map(|o| (o.name.as_str(), o.address.as_str(), o.os.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("alpha", "100.86.235.3", "windows"),
                ("zeta", "100.86.235.2", "linux")
            ]
        );
        let mut asked = asked.lock().unwrap().clone();
        asked.sort();
        let expected: Vec<SocketAddr> = ["100.86.235.2", "100.86.235.3", "100.86.235.4"]
            .iter()
            .map(|ip| SocketAddr::new(ip.parse().unwrap(), 47820))
            .collect();
        assert_eq!(asked, expected, "only online, untagged hosts of this user");
    }

    #[tokio::test]
    async fn run_feeds_the_payload_and_returns_the_output() {
        let outcome = run(&registry_with(true), "grep", b"axe\nbee\n".to_vec())
            .await
            .unwrap();
        assert_eq!(outcome.code, 0);
        let stdout = String::from_utf8_lossy(&outcome.stdout);
        assert!(
            stdout.contains("axe") && !stdout.contains("bee"),
            "{stdout:?}"
        );
    }

    #[tokio::test]
    async fn run_passes_a_failing_exit_code_through() {
        let outcome = run(&registry_with(true), "grep", b"bee\n".to_vec())
            .await
            .unwrap();
        assert_eq!(outcome.code, 1);
        assert!(outcome.stdout.is_empty());
    }

    #[tokio::test]
    async fn run_refuses_unknown_and_disabled_apps() {
        let unknown = run(&registry_with(true), "other", Vec::new()).await;
        assert!(unknown.unwrap_err().to_string().contains("no linked app"));
        let disabled = run(&registry_with(false), "grep", Vec::new()).await;
        assert!(disabled.unwrap_err().to_string().contains("turned off"));
        assert!(registry_with(false).enabled_apps().is_empty());
    }
}
