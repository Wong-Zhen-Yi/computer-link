//! `cl job`: work on another computer that outlasts the connection that
//! started it.
//!
//! A job is started, looked at and stopped by a script sent over SSH
//! (`jobs/posix.sh`, `jobs/windows.ps1`), so the other computer needs only an
//! SSH login. Its files are in `jobs/<id>` in Computer Link's data folder
//! there: what it printed (`output.log`), how it ended, and an `out` folder
//! for its results. This computer keeps a record of each job it started in
//! `jobs/<id>.json` in its own data folder.

use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::lan::Route;
use crate::mcp::ssh::{Remote, ScriptOutput};
use crate::tailscale_log::utc;
use crate::{proto, settings, sync, transfer};

const POSIX: &str = include_str!("jobs/posix.sh");
const WINDOWS: &str = include_str!("jobs/windows.ps1");

/// How long the other computer has to answer. Stopping waits 10 s for the
/// command to end by itself.
const ANSWER: Duration = Duration::from_secs(60);
/// How long a first try at only reading something gets.
const READ: Duration = Duration::from_secs(15);
/// The scripts end with this when they couldn't do what they were asked.
const REFUSED: i32 = 3;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Start a command on another computer and print its job ID.
    ///
    /// The command keeps running when this computer disconnects or turns off.
    /// Put options before the device, and the command after `--`.
    Start {
        /// Folder to run in. `~` and relative paths start at the account's
        /// home folder, which is the default.
        #[arg(long, value_name = "FOLDER")]
        cwd: Option<String>,
        /// Folder for results, which `cl job pull` fetches. A relative path
        /// starts at the folder the command runs in. Created when missing.
        /// The command finds it in CL_JOB_OUT.
        #[arg(long, value_name = "FOLDER")]
        output: Option<String>,
        /// Your account's name on the other computer. Defaults to the one
        /// saved in the launcher's Terminal, or else your SSH configuration.
        #[arg(long, short)]
        user: Option<String>,
        /// SSH port. Defaults to your SSH configuration (normally 22).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Tailscale device name or IP.
        device: String,
        /// The command: PowerShell on Windows, the account's shell elsewhere.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show whether a job is running, and how it ended.
    Status {
        id: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what a job has printed.
    Logs {
        id: String,
        /// Only the last N lines.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        tail: Option<u32>,
    },
    /// Stop a job and everything it started.
    Stop { id: String },
    /// Copy a job's output folder to this computer.
    ///
    /// A one-way sync: only what changed is copied, and nothing goes back.
    /// Needs Computer Link hosting on the job's computer.
    Pull {
        id: String,
        /// Folder on this computer to copy into, created when missing.
        /// Without it, a folder named after the job in your received-files
        /// folder (Downloads unless changed).
        #[arg(long, value_name = "FOLDER")]
        to: Option<PathBuf>,
        /// Also delete what the job's output folder doesn't have from the
        /// local one. Shows what that is and asks first.
        #[arg(long)]
        delete: bool,
        /// List what would change, and change nothing.
        #[arg(long, short = 'n')]
        dry_run: bool,
        /// Don't ask before deleting.
        #[arg(long, short)]
        yes: bool,
        /// How to reach the host, as for `cl sync`.
        #[arg(long, value_enum, default_value_t = Route::Tailscale)]
        via: Route,
        /// UDP port the other computer hosts on.
        #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// List the jobs started from this computer, newest first.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    pub async fn run(self) -> Result<()> {
        match self {
            Self::Start {
                cwd,
                output,
                user,
                port,
                device,
                command,
            } => {
                let start = Start {
                    device,
                    command: command.join(" "),
                    cwd,
                    output,
                    user,
                    port,
                };
                let job = start.run(true).await?;
                // Only the ID on standard output, for scripts.
                println!("{}", job.id);
                eprintln!(
                    "[cl] running on {}. `cl job status {}` shows how it goes.",
                    job.device, job.id
                );
            }
            Self::Status { id, json } => {
                let job = status(&id, true).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&job)?);
                } else {
                    print!("{}", job.describe());
                }
            }
            Self::Logs { id, tail } => {
                logs(&id, tail, true, true).await?;
            }
            Self::Stop { id } => print!("{}", stop(&id, true).await?.describe()),
            Self::Pull {
                id,
                to,
                delete,
                dry_run,
                yes,
                via,
                port,
            } => {
                let mut pull = Pull {
                    id,
                    to,
                    delete,
                    dry_run,
                    via,
                    port,
                };
                if delete && !dry_run && !yes {
                    ensure!(
                        std::io::stdin().is_terminal(),
                        "--delete removes local files: look with --dry-run first, then add --yes"
                    );
                    pull.dry_run = true;
                    print_report(&pull.run(true).await?)?;
                    if !confirmed("Make these changes?")? {
                        eprintln!("[cl] nothing was changed");
                        return Ok(());
                    }
                    pull.dry_run = false;
                }
                print_report(&pull.run(true).await?)?;
            }
            Self::List { json } => {
                let jobs = list()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&jobs)?);
                } else {
                    for job in jobs {
                        println!(
                            "{:<28} {:<9} {}  {}",
                            job.id,
                            job.state.name(),
                            time_text(job.started_at),
                            job.command.lines().next().unwrap_or_default()
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Asked for, with no answer yet.
    Starting,
    Running,
    Finished,
    /// Ended by `cl job stop`.
    Stopped,
    /// Neither running nor finished: the computer restarted, or something
    /// else ended it.
    Lost,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::Lost => "lost",
        }
    }

    /// Whether a job in this state stays in it.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Finished | Self::Stopped)
    }
}

/// A job this computer started, as last heard of.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub device: String,
    pub command: String,
    pub state: State,
    /// Unix seconds. This computer's clock until the other one answers.
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i32>,
    /// The job's folder on the other computer.
    pub folder: Option<String>,
    /// Where its results go, on the other computer.
    pub output: Option<String>,
    pub log_bytes: Option<u64>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

impl Job {
    fn describe(&self) -> String {
        let mut text = format!("{} on {}: {}", self.id, self.device, self.state.name());
        if let Some(code) = self.exit_code {
            text.push_str(&format!(", exit code {code}"));
        }
        text.push_str(&format!("\nstarted  {}\n", time_text(self.started_at)));
        if let Some(ended) = self.ended_at {
            text.push_str(&format!("ended    {}\n", time_text(ended)));
        }
        if let Some(bytes) = self.log_bytes {
            text.push_str(&format!("log      {bytes} bytes\n"));
        }
        if let Some(output) = &self.output {
            text.push_str(&format!("output   {output}\n"));
        }
        text
    }

    fn save(&self) -> Result<()> {
        settings::ensure_private_dir(&folder()?)?;
        settings::atomic_write(&file(&self.id)?, |file| {
            Ok(serde_json::to_writer_pretty(file, self)?)
        })
    }

    /// Takes in what a script said about the job.
    fn update(&mut self, answer: &str) -> Result<()> {
        let mut state = None;
        for line in answer.lines() {
            let Some((key, value)) = line.trim_end_matches('\r').split_once('=') else {
                continue;
            };
            match key {
                "state" => {
                    state = Some(match value {
                        "running" => State::Running,
                        "finished" => State::Finished,
                        "stopped" => State::Stopped,
                        _ => State::Lost,
                    });
                }
                "dir" => self.folder = Some(value.into()),
                "out" => self.output = Some(value.into()),
                "started" => self.started_at = value.trim().parse().unwrap_or(self.started_at),
                "ended" => self.ended_at = value.trim().parse().ok(),
                "exit_code" => self.exit_code = value.trim().parse().ok(),
                "log_bytes" => self.log_bytes = value.trim().parse().ok(),
                _ => {}
            }
        }
        self.state = state
            .with_context(|| format!("{} gave no answer about the job: {}", self.device, answer))?;
        Ok(())
    }

    async fn ask(
        &self,
        action: &str,
        lines: Option<u32>,
        attended: bool,
        show: bool,
    ) -> Result<ScriptOutput> {
        let remote = Remote::find(&self.device, self.user.clone(), self.port).await?;
        let request = Request {
            id: &self.id,
            action,
            lines,
            ..Request::default()
        };
        let script = request.script(remote.is_windows());
        // A connection can hang. Only reading is safe to repeat, and only when nobody could
        // be busy typing a password.
        if matches!(action, "status" | "logs") && !show && !could_prompt(attended) {
            match remote
                .run_script(script.clone(), Some(READ), attended, show)
                .await
            {
                Ok(output) => {
                    check(&output, &self.device)?;
                    return Ok(output);
                }
                Err(e) => log::debug!("asking {} again: {e:#}", self.device),
            }
        }
        // A long log takes as long as it takes.
        let limit = (!show).then_some(ANSWER);
        let output = remote.run_script(script, limit, attended, show).await?;
        check(&output, &self.device)?;
        Ok(output)
    }
}

/// Whether SSH could be waiting for someone to type.
fn could_prompt(attended: bool) -> bool {
    attended && std::io::stderr().is_terminal()
}

fn check(output: &ScriptOutput, device: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    match output.stderr.trim() {
        "" => bail!("{device} answered with {}", output.status),
        why => bail!("{why}"),
    }
}

/// What one of the scripts is asked to do.
#[derive(Default)]
struct Request<'a> {
    id: &'a str,
    action: &'a str,
    command: &'a str,
    cwd: &'a str,
    output: &'a str,
    lines: Option<u32>,
}

impl Request<'_> {
    fn script(&self, windows: bool) -> String {
        let lines = self.lines.map(|n| n.to_string()).unwrap_or_default();
        let variables = [
            ("id", self.id),
            ("action", self.action),
            ("command", self.command),
            ("cwd", self.cwd),
            ("out", self.output),
            ("lines", &lines),
        ];
        let mut script = String::new();
        for (name, value) in variables {
            script.push_str(&if windows {
                // Standard input there isn't UTF-8.
                let bytes = base64(value.as_bytes());
                format!(
                    "${name} = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{bytes}'))\n"
                )
            } else {
                format!("{name}='{}'\n", value.replace('\'', r"'\''"))
            });
        }
        if windows {
            script + WINDOWS
        } else {
            // Built on Windows, the script can have Windows line ends, and so
            // can a command typed there. `sh` would choke on them.
            (script + POSIX).replace("\r\n", "\n")
        }
    }
}

pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for group in bytes.chunks(3) {
        let bits = group
            .iter()
            .chain([&0, &0])
            .take(3)
            .fold(0u32, |bits, byte| bits << 8 | u32::from(*byte));
        for i in 0..4 {
            text.push(if i <= group.len() {
                char::from(ALPHABET[(bits >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

/// A job to start.
pub struct Start {
    pub device: String,
    pub command: String,
    pub cwd: Option<String>,
    pub output: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

impl Start {
    /// `attended` allows SSH to ask for a password or a host key.
    pub async fn run(self, attended: bool) -> Result<Job> {
        ensure!(!self.command.trim().is_empty(), "supply a command to run");
        let remote = Remote::find(&self.device, self.user.clone(), self.port).await?;
        let mut job = Job {
            id: new_id(&remote.name)?,
            device: remote.name.clone(),
            command: self.command,
            state: State::Starting,
            started_at: now(),
            ended_at: None,
            exit_code: None,
            folder: None,
            output: None,
            log_bytes: None,
            user: self.user,
            port: self.port,
        };
        // Saved first, so a job whose start got no answer can still be found.
        job.save()?;
        let script = Request {
            id: &job.id,
            action: "start",
            command: &job.command,
            cwd: self.cwd.as_deref().unwrap_or_default(),
            output: self.output.as_deref().unwrap_or_default(),
            lines: None,
        }
        .script(remote.is_windows());
        let output = match remote
            .run_script(script, Some(ANSWER), attended, false)
            .await
        {
            Ok(output) => output,
            Err(e) => return Err(e.context(unsure(&job))),
        };
        if let Err(e) = check(&output, &job.device) {
            if output.reached && output.status.code() != Some(REFUSED) {
                return Err(e.context(unsure(&job)));
            }
            let _ = fs::remove_file(file(&job.id)?);
            return Err(e);
        }
        job.update(&output.stdout)?;
        job.save()?;
        Ok(job)
    }
}

fn unsure(job: &Job) -> String {
    format!(
        "the job may or may not have started; `cl job status {}` says which",
        job.id
    )
}

/// Looks a job up, asking its computer unless it has already ended.
pub async fn status(id: &str, attended: bool) -> Result<Job> {
    let mut job = load(id)?;
    if !job.state.is_final() {
        let answer = job.ask("status", None, attended, false).await?;
        job.update(&answer.stdout)?;
        job.save()?;
    }
    Ok(job)
}

pub async fn stop(id: &str, attended: bool) -> Result<Job> {
    let mut job = load(id)?;
    if !job.state.is_final() {
        let answer = job.ask("stop", None, attended, false).await?;
        job.update(&answer.stdout)?;
        job.save()?;
    }
    Ok(job)
}

/// What a job has printed. With `show`, it goes to standard output.
pub async fn logs(id: &str, tail: Option<u32>, attended: bool, show: bool) -> Result<ScriptOutput> {
    load(id)?.ask("logs", tail, attended, show).await
}

/// A job's output folder to copy here.
pub struct Pull {
    pub id: String,
    pub to: Option<PathBuf>,
    pub delete: bool,
    pub dry_run: bool,
    pub via: Route,
    pub port: u16,
}

impl Pull {
    pub async fn run(&self, attended: bool) -> Result<sync::Report> {
        let mut job = load(&self.id)?;
        if job.output.is_none() {
            job = status(&self.id, attended).await?;
        }
        let output = job
            .output
            .with_context(|| format!("job {} has no output folder", job.id))?;
        let local = match &self.to {
            Some(to) => to.clone(),
            None => transfer::folder()?.join(&job.id),
        };
        let mut options = sync::Options::new(
            job.device,
            self.port,
            self.via,
            &local,
            Some(&output),
            true,
            sync::Job {
                delete: self.delete,
                dry_run: self.dry_run,
                ..Default::default()
            },
        )?;
        // Named whole, the folder has to exist. A missing subfolder would
        // read as empty, and `delete` would then empty the local copy.
        options.folder = Some(output);
        options.subfolder = None;
        sync::once(&options).await
    }
}

/// The sync has already logged each change.
fn print_report(report: &sync::Report) -> Result<()> {
    for failure in &report.failed {
        eprintln!("{failure}");
    }
    println!(
        "{} to {}: {}",
        report.source, report.destination, report.summary
    );
    ensure!(report.failed.is_empty(), "some files were not copied");
    Ok(())
}

fn confirmed(question: &str) -> Result<bool> {
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// The jobs started from this computer, newest first.
pub fn list() -> Result<Vec<Job>> {
    let entries = match fs::read_dir(folder()?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("could not read the list of jobs"),
    };
    let mut jobs: Vec<Job> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| serde_json::from_slice(&fs::read(entry.path()).ok()?).ok())
        .collect();
    jobs.sort_by_key(|job| std::cmp::Reverse(job.started_at));
    Ok(jobs)
}

pub fn load(id: &str) -> Result<Job> {
    match fs::read(file(id)?) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("the record of job {id} is damaged")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("this computer has started no job `{id}`; `cl job list` shows them")
        }
        Err(e) => Err(e).with_context(|| format!("could not read the record of job {id}")),
    }
}

/// Takes a job off the list. Its files on the other computer stay.
pub fn forget(id: &str) -> Result<()> {
    fs::remove_file(file(id)?).with_context(|| format!("could not remove the record of job {id}"))
}

fn folder() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("jobs"))
}

/// Where a job is recorded. Its ID is checked, because it becomes part of a
/// path here and of a script there.
fn file(id: &str) -> Result<PathBuf> {
    ensure!(
        !id.is_empty()
            && id.len() <= 80
            && !id.starts_with('-')
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "`{id}` is not a job ID"
    );
    Ok(folder()?.join(format!("{id}.json")))
}

fn new_id(device: &str) -> Result<String> {
    let name: String = device
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(40)
        .collect();
    let random = ring::rand::generate::<[u8; 4]>(&ring::rand::SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("no random numbers are available"))?
        .expose();
    Ok(format!(
        "{}-{:08x}",
        name.trim_matches('-'),
        u32::from_be_bytes(random)
    )
    .trim_start_matches('-')
    .to_owned())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

fn time_text(at: i64) -> String {
    utc(Duration::from_secs(at.max(0) as u64)).replace(".000Z", "Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        Job {
            id: "pc-0a1b2c3d".into(),
            device: "pc".into(),
            command: "make".into(),
            state: State::Starting,
            started_at: 5,
            ended_at: None,
            exit_code: None,
            folder: None,
            output: None,
            log_bytes: None,
            user: None,
            port: None,
        }
    }

    #[test]
    fn answers_update_the_record() {
        let mut job = job();
        job.update("state=running\r\ndir=C:\\a=b\r\nout=C:\\a=b\\out\r\nstarted=100\r\n")
            .unwrap();
        assert_eq!(job.state, State::Running);
        assert_eq!(job.folder.as_deref(), Some(r"C:\a=b"));
        assert_eq!((job.started_at, job.ended_at), (100, None));
        job.update("state=finished\nexit_code=-1\nended=160\nlog_bytes=12\n")
            .unwrap();
        assert_eq!(job.state, State::Finished);
        assert_eq!(job.exit_code, Some(-1));
        assert_eq!((job.ended_at, job.log_bytes), (Some(160), Some(12)));
        assert!(job.update("command not found").is_err());
    }

    #[test]
    fn ids_are_safe_in_paths_and_scripts() {
        let id = new_id("Wong's Mac_Book").unwrap();
        assert!(id.starts_with("wongsmacbook-"), "{id}");
        assert!(file(&id).is_ok());
        assert!(file(&new_id("電腦").unwrap()).is_ok());
        for bad in ["", "../x", "a/b", "a b", "$(x)", "-n", "A", "a.json"] {
            assert!(file(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn base64_matches_the_standard() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn windows_scripts_are_ascii_and_carry_no_raw_command() {
        let script = Request {
            id: "pc-1",
            action: "start",
            command: "Write-Output '電腦’; exit'",
            ..Request::default()
        }
        .script(true);
        assert!(script.is_ascii());
        assert!(!script.contains("Write-Output"));
    }

    #[test]
    fn posix_scripts_never_have_windows_line_ends() {
        let script = Request {
            id: "pc-1",
            action: "start",
            command: "a\r\nb",
            ..Request::default()
        }
        .script(false);
        assert!(!script.contains('\r'));
        assert!(script.contains("command='a\nb'\n"));
    }

    /// Runs the POSIX script as `sh` on the other computer would.
    #[cfg(unix)]
    fn sh(home: &std::path::Path, request: &Request) -> std::process::Output {
        use std::io::Write;
        let mut child = std::process::Command::new("sh")
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("SHELL", "/bin/sh")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(request.script(false).as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    }

    #[cfg(unix)]
    fn ask(home: &std::path::Path, action: &str) -> Job {
        let output = sh(
            home,
            &Request {
                id: "pc-1",
                action,
                ..Request::default()
            },
        );
        assert!(output.status.success(), "{output:?}");
        let mut job = job();
        job.update(&String::from_utf8(output.stdout).unwrap())
            .unwrap();
        job
    }

    #[cfg(unix)]
    fn ended(home: &std::path::Path) -> Job {
        for _ in 0..100 {
            let job = ask(home, "status");
            if job.state != State::Running {
                return job;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the job is still running");
    }

    #[cfg(unix)]
    #[test]
    fn a_job_runs_detached_and_records_how_it_ended() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        fs::create_dir(home.join("it's work")).unwrap();
        let start = sh(
            home,
            &Request {
                id: "pc-1",
                action: "start",
                command: "pwd; echo \"it's $((1 + 1))\" >&2; echo x >\"$CL_JOB_OUT/result\"; exit 7",
                cwd: "~/it's work",
                ..Request::default()
            },
        );
        assert!(start.status.success(), "{start:?}");
        let job = ended(home);
        assert_eq!(job.state, State::Finished);
        assert_eq!(job.exit_code, Some(7));
        assert!(job.ended_at.unwrap() >= job.started_at);
        let out = PathBuf::from(job.output.unwrap());
        assert_eq!(out, home.join("data/computer-link/jobs/pc-1/out"));
        assert_eq!(fs::read_to_string(out.join("result")).unwrap(), "x\n");

        let logs = |lines| {
            let output = sh(
                home,
                &Request {
                    id: "pc-1",
                    action: "logs",
                    lines,
                    ..Request::default()
                },
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let work = home.join("it's work").canonicalize().unwrap();
        assert_eq!(logs(None), format!("{}\nit's 2\n", work.display()));
        assert_eq!(logs(Some(1)), "it's 2\n");
    }

    #[cfg(unix)]
    #[test]
    fn stopping_a_job_ends_what_it_started() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let start = sh(
            home,
            &Request {
                id: "pc-1",
                action: "start",
                // The first ignores being asked to end.
                command: "sh -c 'trap \"\" TERM; echo $$ >$CL_JOB_OUT/pid; while :; do sleep 1; done' & wait",
                output: "results",
                ..Request::default()
            },
        );
        assert!(start.status.success(), "{start:?}");
        assert_eq!(ask(home, "status").state, State::Running);
        let pid_file = home.join("results/pid");
        for _ in 0..100 {
            if fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let job = ask(home, "stop");
        assert_eq!(job.state, State::Stopped);
        assert!(job.exit_code.is_some() && job.ended_at.is_some());
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "it is still running");
        // And again changes nothing.
        assert_eq!(ask(home, "stop"), job);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_vanished_is_lost_even_if_its_process_id_is_used_again() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("data/computer-link/jobs/pc-1");
        fs::create_dir_all(&dir).unwrap();
        for (name, text) in [
            ("pid", std::process::id().to_string()),
            ("started", "5".into()),
            ("out-path", "/x".into()),
        ] {
            fs::write(dir.join(name), text).unwrap();
        }
        assert_eq!(ask(home.path(), "status").state, State::Lost);
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_cannot_start_is_refused() {
        let home = tempfile::tempdir().unwrap();
        for request in [
            Request {
                id: "pc-1",
                action: "start",
                command: "true",
                cwd: "nowhere",
                ..Request::default()
            },
            Request {
                id: "pc-1",
                action: "status",
                ..Request::default()
            },
        ] {
            let output = sh(home.path(), &request);
            assert_eq!(output.status.code(), Some(REFUSED));
            assert!(!output.stderr.is_empty());
        }
        assert!(!home.path().join("data/computer-link/jobs/pc-1").exists());
    }
}
