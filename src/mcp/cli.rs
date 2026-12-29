//! Keep public CLI commands discoverable without duplicating their parsers.
//! Each command runs in its own process so CLI output never enters JSON-RPC.
use super::{Reply, lock};
use anyhow::{Context, Result, ensure};
use clap::{CommandFactory, Parser};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

fn commands() -> impl Iterator<Item = clap::Command> {
    crate::Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
}

fn name(command: &clap::Command) -> String {
    format!("cl_{}", command.get_name().replace('-', "_"))
}

pub(super) fn tools() -> Vec<Value> {
    let mut tools = Vec::new();
    for command in commands() {
        let tool = name(&command);
        let cmd = command.get_name().to_owned();
        let about = command
            .get_about()
            .map(|v| v.to_string())
            .unwrap_or_default();
        let usage = command
            .bin_name(format!("cl {cmd}"))
            .render_usage()
            .to_string();
        let mut properties = json!({
            "args":{"type":"array","items":{"type":"string"},"description":"Individual CLI arguments, excluding cl and the command. Pass [\"--help\"] for options or [\"subcommand\",\"--help\"]."}
        });
        if matches!(cmd.as_str(), "clipboard" | "terminal" | "connect") {
            properties["stdin"] = json!({"type":"string","description":"Literal text to send. Include line endings for terminal commands."});
        }
        if supports_job(&cmd) {
            properties["background"] = json!({"type":"boolean","description":"Return a job ID immediately. Use cl_job to read, write or stop it. Jobs end when MCP disconnects."});
        }
        let extra = match cmd.as_str() {
            "connect" => {
                " Use background for live control. Send newline-terminated mute, unmute, mic-on, mic-off, toggle-stats, toggle-capture, toggle-fullscreen, toggle-system-keys, show or quit via cl_job."
            }
            "mcp" => " Only the log subcommand is available.",
            "computer-use" => " App permission grants require the local CLI.",
            "terminal" => {
                " Use background for an interactive shell. Otherwise stdin is followed by exit."
            }
            _ => "",
        };
        tools.push(json!({
            "name": tool,
            "description": format!("{about}{extra} {usage}"),
            "inputSchema": {"type":"object", "properties":properties}
        }));
    }
    tools.push(json!({
        "name": "cl_job",
        "description": "Read and drain buffered output, send terminal or viewer input, or stop a background Computer Link command in this MCP session.",
        "inputSchema": {
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {"type":"integer", "minimum":1},
                "stdin": {"type":"string"},
                "stop": {"type":"boolean"}
            }
        }
    }));
    tools
}

fn supports_job(cmd: &str) -> bool {
    matches!(
        cmd,
        "connect"
            | "preview"
            | "host"
            | "power-agent"
            | "sync"
            | "terminal"
            | "gui"
            | "update"
            | "send"
            | "get"
            | "backup"
            | "schedule"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[serde(default)]
    args: Vec<String>,
    stdin: Option<String>,
    background: Option<bool>,
}

pub(super) fn lookup(tool: &str) -> Option<String> {
    commands()
        .find(|c| name(c) == tool)
        .map(|c| c.get_name().to_owned())
}

pub(super) async fn run(cmd: String, args: Args) -> Result<Reply> {
    use crate::{Command as Action, controls};
    ensure!(
        args.background.is_none() || supports_job(&cmd),
        "this command cannot run as a background job"
    );
    let parsed = crate::Cli::try_parse_from(
        ["cl", &cmd]
            .into_iter()
            .chain(args.args.iter().map(String::as_str)),
    );
    let cli = match parsed {
        Ok(cli) => cli,
        Err(err) if !err.use_stderr() => return Reply::ok(err.to_string()),
        Err(err) => return Err(err.into()),
    };
    match cli.command {
        Some(Action::Mcp { command: None }) => anyhow::bail!("use the log subcommand"),
        Some(Action::ComputerUse {
            action: Some(crate::computer_use::Action::Session { .. }),
        }) => anyhow::bail!("use computer_use_start, computer_use_step and computer_use_stop"),
        Some(Action::ComputerUse {
            action: Some(crate::computer_use::Action::Allow { .. }),
        }) => anyhow::bail!("grant app access locally with cl computer-use allow"),
        Some(
            Action::Gui {
                ready_file: Some(_),
                ..
            }
            | Action::Host { managed: true, .. }
            | Action::PowerAgent {
                background: true, ..
            }
            | Action::Sync {
                remote_now_ms: Some(_),
                ..
            },
        ) => anyhow::bail!("internal flag"),
        Some(Action::Controls(controls::Command::Clipboard {
            action: controls::Clipboard::Set | controls::Clipboard::Send { .. },
        })) => {
            ensure!(
                args.stdin
                    .as_ref()
                    .is_some_and(|s| s.len() <= crate::clipboard::MAX_TEXT),
                "supply stdin up to 63 KiB"
            );
        }
        Some(Action::Controls(controls::Command::Terminal { .. }) | Action::Connect { .. }) => {}
        _ => ensure!(args.stdin.is_none(), "this command does not take stdin"),
    }
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(&cmd)
        .args(args.args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    let background = args.background.unwrap_or(false);
    let interactive = matches!(cmd.as_str(), "terminal" | "connect") && background;
    command.stdin(if interactive || args.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    if background {
        let mut jobs = lock(&JOBS);
        ensure!(
            jobs.len() < 16,
            "read completed jobs or stop a running job first"
        );
        if let Some(text) = &args.stdin {
            check_input(text)?;
        }
        command.env(crate::events::ENV, "1");
        let mut child = command.spawn().context("could not start Computer Link")?;
        let input = child.stdin.take();
        let (tx, mut rx) = mpsc::channel::<String>(8);
        let output = Arc::new(Mutex::new(Output::default()));
        let collect = collect(child, output.clone());
        let task = tokio::spawn(async move {
            let write = async move {
                if let Some(mut pipe) = input {
                    if let Some(text) = args.stdin {
                        pipe.write_all(text.as_bytes()).await?;
                    }
                    while let Some(text) = rx.recv().await {
                        pipe.write_all(text.as_bytes()).await?;
                    }
                }
                anyhow::Ok(())
            };
            tokio::pin!(collect);
            tokio::select! {
                status=&mut collect=>status,
                result=write=>{result?;collect.await}
            }
        });
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        jobs.insert(
            id,
            Job {
                task,
                output,
                input: interactive.then_some(tx),
            },
        );
        return Reply::json(&json!({"id":id}), false);
    }
    let mut child = command.spawn().context("could not start Computer Link")?;
    let input = child.stdin.take();
    let output = Arc::new(Mutex::new(Output::default()));
    let write = async move {
        if let (Some(mut pipe), Some(text)) = (input, args.stdin) {
            pipe.write_all(text.as_bytes()).await?;
        }
        anyhow::Ok(())
    };
    let (status, ()) = tokio::try_join!(collect(child, output.clone()), write)?;
    reply(&mut lock(&output), Some(status))
}

fn check_input(text: &str) -> Result<()> {
    ensure!(text.len() <= 64 * 1024, "send at most 64 KiB per call");
    Ok(())
}

// Drain both pipes throughout a command, including while a client is idle.
const MAX_OUTPUT: usize = 1024 * 1024;
#[derive(Default)]
struct Output {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    output: &Mutex<Output>,
    error: bool,
) -> Result<()> {
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        let mut out = lock(output);
        let bytes = if error {
            &mut out.stderr
        } else {
            &mut out.stdout
        };
        let keep = n.min(MAX_OUTPUT - bytes.len());
        bytes.extend_from_slice(&buf[..keep]);
        out.truncated |= keep < n;
    }
}

async fn collect(mut child: Child, output: Arc<Mutex<Output>>) -> Result<std::process::ExitStatus> {
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, (), ()) = tokio::try_join!(
        async { Ok(child.wait().await?) },
        drain(stdout, &output, false),
        drain(stderr, &output, true)
    )?;
    Ok(status)
}

fn reply(out: &mut Output, status: Option<std::process::ExitStatus>) -> Result<Reply> {
    let out = std::mem::take(out);
    Reply::json(
        &json!({
            "running": status.is_none(),
            "exit_code": status.and_then(|s|s.code()),
            "stdout": String::from_utf8_lossy(&out.stdout),
            "stderr": String::from_utf8_lossy(&out.stderr),
            "truncated": out.truncated,
        }),
        status.is_some_and(|s| !s.success()),
    )
}

struct Job {
    task: tokio::task::JoinHandle<Result<std::process::ExitStatus>>,
    output: Arc<Mutex<Output>>,
    input: Option<mpsc::Sender<String>>,
}
static NEXT: AtomicU64 = AtomicU64::new(1);
static JOBS: LazyLock<Mutex<HashMap<u64, Job>>> = LazyLock::new(Default::default);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobArgs {
    id: u64,
    stdin: Option<String>,
    #[serde(default)]
    stop: bool,
}

pub(super) async fn job(args: JobArgs) -> Result<Reply> {
    let id = args.id;
    let job = {
        let mut jobs = lock(&JOBS);
        let job = jobs.get_mut(&id).context("unknown job in this session")?;
        if args.stop {
            ensure!(args.stdin.is_none(), "cannot write while stopping");
            job.task.abort();
        } else if !job.task.is_finished() {
            if let Some(text) = args.stdin {
                check_input(&text)?;
                job.input
                    .as_ref()
                    .context("only terminal and viewer jobs accept stdin")?
                    .try_send(text)
                    .map_err(|_| anyhow::anyhow!("job input is busy or closed"))?;
            }
            return reply(&mut lock(&job.output), None);
        }
        jobs.remove(&id).unwrap()
    };
    if args.stop {
        let _ = job.task.await;
        return Reply::ok("Stopped the local Computer Link job.");
    }
    let status = job.task.await??;
    reply(&mut lock(&job.output), Some(status))
}
