//! `cl mcp`: a Model Context Protocol server, so coding agents such as Claude
//! Code and Codex can use Computer Link. It speaks JSON-RPC 2.0 over stdin and stdout,
//! one message per line (the MCP stdio transport), and offers the launcher's
//! main actions as tools. Standard output carries only protocol messages;
//! logs go to standard error, which both agents keep in their own logs.
//!
//! The desktop and file tools use Computer Link's authenticated connections. Remote
//! commands use SSH to the selected device's Tailscale IP.

mod forward;
mod jobs;
mod launch;
mod log;
mod policy;
mod power;
pub mod ssh;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use policy::{Action, Policy};

use crate::lan::Route;
use crate::{client, launcher, monitors, proto, sync, transfer};

/// The name agents list the server under.
pub const NAME: &str = "computer-link";

/// Protocol revisions this server speaks, newest first. A client that asks
/// for one of them gets it back; any other client gets the newest.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// How long `start_session` waits for the session to connect. The client
/// gives up on the host after 15 s, and LAN pairing comes first.
const SESSION_WAIT: Duration = Duration::from_secs(25);

const INSTRUCTIONS: &str = "Computer Link connects this computer to the user's own \
devices on their Tailscale tailnet. Call list_devices first to find device names and which ones \
are hosting. list_monitors lists a device's connected monitors; use screen indexes with \
start_session's monitor argument. \
send_files copies local files or folders to a device. get_files downloads files or \
folders from a device to this computer. sync_folder mirrors a folder to or from \
a device, copying only what changed. run_command runs a shell command over \
SSH on one of the user's devices and returns its exit status and output. On Windows it wraps \
GUI launches so they appear on the interactive desktop. start_job runs a command that may take \
longer than a tool call; job_status, job_logs and stop_job follow it, and pull_job copies its \
results here. start_forward makes a server on a device reachable on this computer. \
power_device sleeps, restarts, shuts down or wakes a device. launch_app starts a GUI program on a \
device, preferring Computer Link hosting and falling back to SSH. start_session opens a \
remote desktop window on this computer that the user watches and controls; the agent cannot see \
or control the remote screen itself. open_launcher opens the Computer Link app window.";

type Out = Arc<Mutex<std::io::Stdout>>;
/// How to cancel each tool call still running, by its request ID as JSON.
type Running = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

#[derive(clap::Subcommand)]
pub enum Subcommand {
    /// Show what coding agents have asked Computer Link to do on this computer.
    Log {
        /// How many of the newest commands to show.
        #[arg(long, short = 'n', default_value_t = 50)]
        lines: usize,
        /// Include messages that run no tool, such as initialize and tools/list.
        #[arg(long)]
        all: bool,
        /// Print each command as a line of JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn main(command: Option<Subcommand>) -> Result<()> {
    match command {
        None => run(),
        Some(Subcommand::Log { lines, all, json }) => log::show(lines, all, json),
    }
}

fn run() -> Result<()> {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?,
    );
    let running = Running::default();
    ::log::debug!("MCP server ready on stdin and stdout");
    for line in std::io::stdin().lock().lines() {
        let line = line.context("could not read from the MCP client")?;
        if line.trim().is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Value>(&line) {
            Ok(message) => message,
            Err(e) => {
                log::invalid(&e.to_string());
                send(
                    &out,
                    &failure(Value::Null, PARSE_ERROR, format!("invalid JSON: {e}")),
                );
                continue;
            }
        };
        let pending = log::request(&message);
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("notifications/cancelled") {
            let id = message["params"]["requestId"].to_string();
            if let Some(cancel) = lock(&running).remove(&id) {
                let _ = cancel.send(());
            }
        } else if method == Some("tools/call") {
            // A call can take minutes (sending a large file), so it runs on
            // its own thread and other requests are answered meanwhile.
            let (out, runtime, running) = (out.clone(), runtime.clone(), running.clone());
            // Registered here, so a cancellation on the next line finds it.
            let id = message["id"].to_string();
            let (cancel, cancelled) = oneshot::channel();
            lock(&running).insert(id.clone(), cancel);
            std::thread::spawn(move || {
                runtime.block_on(answer(message, pending, cancelled, &out));
                lock(&running).remove(&id);
            });
        } else {
            let (_cancel, cancelled) = oneshot::channel();
            runtime.block_on(answer(message, pending, cancelled, &out));
        }
    }
    // The client closed stdin, which is how MCP clients shut a server down.
    forward::stop_all();
    ::log::debug!("MCP client disconnected");
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handles one message, logs how it went and sends any reply. Cancelling
/// drops the work, which closes its connection or SSH process, and sends no
/// reply, as MCP asks.
async fn answer(
    message: Value,
    pending: Option<log::Pending>,
    cancelled: oneshot::Receiver<()>,
    out: &Out,
) {
    let reply = tokio::select! {
        reply = handle(message) => reply,
        // Only a sent cancellation counts, not a dropped sender.
        Ok(()) = cancelled => {
            if let Some(pending) = pending {
                pending.cancelled();
            }
            return;
        }
    };
    if let Some(reply) = reply {
        if let Some(pending) = pending {
            pending.answered(&reply);
        }
        send(out, &reply);
    }
}

fn send(out: &Out, message: &Value) {
    let mut out = lock(out);
    let written = serde_json::to_writer(&mut *out, message)
        .map_err(std::io::Error::from)
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    if let Err(e) = written {
        ::log::warn!("could not answer the MCP client: {e}");
    }
}

/// Answers one message, or returns `None` for notifications and responses.
async fn handle(message: Value) -> Option<Value> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response or a batch. This server sends no requests, and MCP
        // dropped batches in 2025-06-18.
        return message
            .get("id")
            .is_none()
            .then(|| failure(Value::Null, INVALID_REQUEST, "expected a JSON-RPC request"));
    };
    // Notifications (`notifications/initialized`, `notifications/cancelled`)
    // need no answer.
    let id = message.get("id")?.clone();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => call(&params).await,
        _ => Err((METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, why)) => failure(id, code, why),
    })
}

fn failure(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn initialize(params: &Value) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| Some(**v) == asked)
        .unwrap_or(&PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": NAME,
            "title": "Computer Link",
            "version": env!("COMPUTER_LINK_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

fn port_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": 65535,
        "description": format!("The host's Computer Link port. Defaults to {}.", proto::DEFAULT_PORT),
    })
}

fn device_schema() -> Value {
    json!({
        "type": "string",
        "description": "Device name from list_devices, MagicDNS name or Tailscale IP.",
    })
}

fn via_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["tailscale", "auto", "lan"],
        "description": "tailscale (the default) connects over Tailscale. auto prefers a shared \
            LAN when available and falls back to Tailscale; lan requires a shared LAN.",
    })
}

fn confirm_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "The user has agreed to this exact action. Set it only when a call was \
            refused for lack of it, after asking them.",
    })
}

fn route(via: Option<&str>) -> Result<Route> {
    match via {
        None => Ok(Route::Tailscale),
        Some(via) => Route::from_arg(via)
            .with_context(|| format!("via must be tailscale, auto or lan, not `{via}`")),
    }
}

fn tools() -> Value {
    let mut tools = json!([
        {
            "name": "list_devices",
            "title": "List devices",
            "description": "List this account's devices on the tailnet: OS, Tailscale address, \
                whether Tailscale reaches it directly or through a relay, and whether Computer Link is \
                hosting there (and free, or already in a session), and the git commit each host and \
                this computer run, so mismatched versions are easy to spot. `capabilities` says \
                what each can do: cores, gpu, nvenc, on_battery, display_available, can_wake and \
                free_disk_bytes. Choose a device by these rather than by its name. null means \
                unknown.",
            "inputSchema": {
                "type": "object",
                "properties": { "port": port_schema() },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        },
        {
            "name": "send_files",
            "title": "Send files",
            "description": "Send files or folders from this computer to a hosting device. They \
                are saved in `to`, or else its received-files folder (Downloads unless the user \
                chose another). An existing file is never replaced; a copy gets a numbered name. \
                Folders are copied into a folder of the same name without deleting anything, and \
                checked against the destination by SHA-256 to re-send any differing files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Files or folders to send. Use absolute paths.",
                    },
                    "to": {
                        "type": "string",
                        "description": "Folder on the device to save into, which must exist. \
                            `~` and relative paths start at its home folder. Defaults to its \
                            received-files folder.",
                    },
                    "verify": {
                        "type": "boolean",
                        "description": "Require strict verification that the destination is \
                            byte-for-byte identical to the original (fails if the host is too old \
                            to verify or if a destination folder has extra items).",
                    },
                    "via": via_schema(),
                    "port": port_schema(),
                },
                "required": ["device", "paths"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            },
        },
        {
            "name": "get_files",
            "title": "Get files",
            "description": "Download files or folders from a hosting device to this computer. \
                They are saved in `to`, or else this computer's received-files folder (Downloads \
                unless changed). An existing file is never replaced; a copy gets a numbered name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Files or folders on the device. `~` and relative paths \
                            start at its home folder.",
                    },
                    "to": {
                        "type": "string",
                        "description": "Folder on this computer to save into, which must exist. \
                            Defaults to this computer's received-files folder.",
                    },
                    "via": via_schema(),
                    "port": port_schema(),
                },
                "required": ["device", "paths"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            },
        },
        {
            "name": "sync_folder",
            "title": "Sync a folder",
            "description": "Mirror a folder from this computer to a hosting device (push, the \
                default) or from the device to this computer (pull), copying only new and \
                changed files, compared by size and modification time. Changed files at the \
                destination are replaced by the source's copy; with `delete`, what the source \
                lacks is deleted from the destination. One-way: nothing is copied back. Use \
                `dry_run` first to see what would change. Links are skipped.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "local": {
                        "type": "string",
                        "description": "Folder on this computer. Use an absolute path. A pull \
                            creates it when missing.",
                    },
                    "remote": {
                        "type": "string",
                        "description": "Folder on the device. `~` and relative paths start at \
                            its home folder. The folder it is in must exist; the folder itself \
                            is created when missing. Required for a pull; a push defaults to a \
                            folder named like `local` in its received-files folder.",
                    },
                    "direction": {
                        "type": "string",
                        "enum": ["push", "pull"],
                        "default": "push",
                    },
                    "delete": {
                        "type": "boolean",
                        "description": "Also delete files and folders the source doesn't have \
                            from the destination.",
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "Only list what would change.",
                    },
                    "exclude": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "File and folder names to leave out on both sides; \
                            `*` and `?` are wildcards, e.g. `node_modules` or `*.tmp`.",
                    },
                    "confirm": confirm_schema(),
                    "via": via_schema(),
                    "port": port_schema(),
                },
                "required": ["device", "local"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": true,
                "openWorldHint": false,
            },
        },
        {
            "name": "run_command",
            "title": "Run a remote command",
            "description": "Run a non-interactive shell command on one of your Tailscale devices \
                over SSH. Requires a trusted SSH host key and working non-interactive SSH login. \
                Returns the exit code, stdout, stderr, and output truncation flags. Use the \
                remote account's shell syntax. Long output keeps its start and end, and a command \
                that times out returns what it printed so far. On Windows, commands that look like GUI app \
                launches are started on the interactive desktop.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "command": { "type": "string", "minLength": 1 },
                    "user": { "type": "string", "description": "Optional SSH login: the account's name on that device. Defaults to the one saved for it in Computer Link's Terminal, or else the SSH client's configured user." },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535,
                              "description": "Optional SSH port. Defaults to the SSH client's configured port (normally 22)." },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": ssh::MAX_TIMEOUT,
                                         "default": ssh::DEFAULT_TIMEOUT },
                    "confirm": confirm_schema(),
                },
                "required": ["device", "command"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        },
        {
            "name": "launch_app",
            "title": "Launch a GUI app",
            "description": "Start a program on one of your Tailscale devices so it appears on \
                that computer's interactive desktop. Prefers Computer Link hosting when the \
                device is hosting; otherwise uses SSH (with an interactive trampoline on \
                Windows). Prefer this over run_command for GUI apps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "program": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Absolute path to the program, or a PATH name without directories.",
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Arguments passed to the program. Not interpreted by a shell.",
                    },
                    "port": port_schema(),
                    "user": {
                        "type": "string",
                        "description": "Optional SSH login used only for the SSH fallback.",
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": ssh::MAX_TIMEOUT,
                        "description": "SSH fallback timeout. Defaults to 60 seconds.",
                    },
                    "confirm": confirm_schema(),
                },
                "required": ["device", "program"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        },
        {
            "name": "start_session",
            "title": "Start a desktop session",
            "description": "Open a window on this computer that shows a hosting device's \
                desktop and sends it the user's keyboard and mouse. Returns once it connects. \
                Only one session runs on a host at a time. Needs this computer's graphical \
                desktop; the session keeps running after the agent finishes, until the user \
                closes the window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "view_only": {
                        "type": "boolean",
                        "description": "Watch only: send no keyboard or mouse input.",
                    },
                    "via": via_schema(),
                    "port": port_schema(),
                    "monitor": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Which monitor to capture when the host has several, starting at 0. Omit it for the whole desktop on Linux, or the host's default monitor on Windows and macOS.",
                    },
                },
                "required": ["device"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            },
        },
        {
            "name": "open_launcher",
            "title": "Open the Computer Link window",
            "description": "Open the Computer Link app window on this computer, or bring it to the front \
                if it is already open.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false,
            },
        },
        {
            "name": "list_monitors",
            "title": "List monitors",
            "description": "List connected monitors on this computer or a hosting Tailscale device, \
                including geometry and primary flag. Use screen index values with start_session's monitor argument. Omit \
                device to list this computer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": {
                        "type": "string",
                        "description": "Device name from list_devices, MagicDNS name or Tailscale IP. \
                            Omit for this computer.",
                    },
                    "port": port_schema(),
                },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        },
    ]);
    let list = tools.as_array_mut().expect("the tools are a list");
    list.extend(jobs::tools());
    list.extend(forward::tools());
    list.push(power::tool());
    for tool in list {
        tool["inputSchema"]["additionalProperties"] = false.into();
    }
    tools
}

async fn call(params: &Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "tools/call needs a tool name".to_string()))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(args) => args.clone(),
    };
    let outcome = match name {
        "list_devices" => with(args, list_devices).await,
        "send_files" => with(args, send_files).await,
        "get_files" => with(args, get_files).await,
        "sync_folder" => with(args, sync_folder).await,
        "run_command" => with(args, ssh::run_command).await,
        "launch_app" => with(args, launch::run).await,
        "start_session" => with(args, start_session).await,
        "open_launcher" => parse(args).and_then(|NoArgs {}| open_launcher()),
        "list_monitors" => with(args, list_monitors).await,
        "start_job" => with(args, jobs::start).await,
        "job_status" => with(args, jobs::status).await,
        "job_logs" => with(args, jobs::logs).await,
        "stop_job" => with(args, jobs::stop).await,
        "pull_job" => with(args, jobs::pull).await,
        "list_jobs" => with(args, jobs::list).await,
        "start_forward" => with(args, forward::start).await,
        "list_forwards" => with(args, forward::list).await,
        "stop_forward" => with(args, forward::stop).await,
        "power_device" => with(args, power::run).await,
        _ => return Err((INVALID_PARAMS, format!("unknown tool `{name}`"))),
    };
    let (text, failed) = match outcome {
        Ok(Reply { text, failed }) => (text, failed),
        Err(e) => (format!("{e:#}"), true),
    };
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "isError": failed,
    }))
}

/// A tool's answer for the agent.
struct Reply {
    text: String,
    failed: bool,
}

impl Reply {
    fn ok(text: impl Into<String>) -> Result<Self> {
        Ok(Self {
            text: text.into(),
            failed: false,
        })
    }
}

/// Parses a tool's arguments and runs it.
async fn with<T: serde::de::DeserializeOwned>(
    args: Value,
    tool: impl AsyncFnOnce(T) -> Result<Reply>,
) -> Result<Reply> {
    tool(parse(args)?).await
}

/// Arguments no tool knows are refused: ignoring a misspelled `dry_run` would
/// really change files.
fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("invalid arguments")
}

fn default_port() -> u16 {
    proto::DEFAULT_PORT
}

fn check_port(port: u16) -> Result<u16> {
    ensure!(port != 0, "port must be between 1 and 65535");
    Ok(port)
}

/// The arguments of a tool that takes none.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PortArgs {
    #[serde(default = "default_port")]
    port: u16,
}

async fn list_devices(args: PortArgs) -> Result<Reply> {
    let devices = client::survey(check_port(args.port)?).await?;
    if devices.is_empty() {
        return Reply::ok("No other devices of yours are on the tailnet.");
    }
    let text = serde_json::to_string_pretty(&client::devices_json(devices))?;
    Reply::ok(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMonitorsArgs {
    device: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
}

async fn list_monitors(args: ListMonitorsArgs) -> Result<Reply> {
    let port = check_port(args.port)?;
    let snap = monitors::snapshot(args.device.as_deref(), port).await?;
    Reply::ok(serde_json::to_string_pretty(&snap.to_json())?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    device: String,
    paths: Vec<PathBuf>,
    to: Option<String>,
    #[serde(default)]
    verify: bool,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
}

async fn send_files(args: SendArgs) -> Result<Reply> {
    ensure!(
        !args.paths.is_empty(),
        "name at least one file or folder to send"
    );
    let cwd = std::env::current_dir().ok();
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for path in &args.paths {
        let path = match &cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path.clone(),
        };
        let meta =
            fs::metadata(&path).with_context(|| format!("cannot read {}", path.display()))?;
        if meta.is_dir() {
            dirs.push(path);
        } else if meta.is_file() {
            files.push(path);
        } else {
            bail!("{} is neither a file nor a folder", path.display());
        }
    }
    let policy = Policy::of(&args.device).await?;
    Policy::named_folder(policy.as_ref(), args.to.as_deref(), "to")?;
    let route = route(args.via.as_deref())?;
    let port = check_port(args.port)?;
    let mut lines = Vec::new();
    let mut failed = 0;
    if !files.is_empty() {
        let mut target =
            transfer::Target::connect(&args.device, port, args.to.clone(), route).await?;
        lines.push(format!(
            "Sending to {} over {}, into {}.",
            target.host, target.via, target.folder
        ));
        for path in &files {
            match target.send_verified(path, args.verify).await {
                Ok(sent) if sent.skipped => {
                    lines.push(format!(
                        "skipped {} (already identical as {})",
                        path.display(),
                        sent.name
                    ));
                }
                Ok(sent) => {
                    let suffix = if sent.verified {
                        " (verified identical)"
                    } else {
                        ""
                    };
                    lines.push(format!("sent {} as {}{suffix}", path.display(), sent.name));
                }
                Err(e) => {
                    failed += 1;
                    lines.push(format!("could not send {}: {e:#}", path.display()));
                }
            }
        }
        target.close().await;
    }
    for dir in &dirs {
        let remote = sync::remote_subfolder(dir, args.to.as_deref());
        let job = sync::Job {
            verify: true,
            strict_verify: args.verify,
            ..Default::default()
        };
        let opts = sync::Options::new(
            args.device.clone(),
            port,
            route,
            dir,
            remote.as_deref(),
            false,
            job,
        )?;
        match sync::once(&opts).await {
            Ok(report) if report.failed.is_empty() => lines.push(format!(
                "sent folder {} to {} over {} ({})",
                dir.display(),
                report.destination,
                report.via,
                report.summary
            )),
            Ok(report) => {
                failed += 1;
                lines.push(format!(
                    "could not send all of {}: {}",
                    dir.display(),
                    report.failed.join("; ")
                ));
            }
            Err(e) => {
                failed += 1;
                lines.push(format!("could not send {}: {e:#}", dir.display()));
            }
        }
    }
    let total = files.len() + dirs.len();
    // With one item, the line above already says it was not sent.
    if failed > 0 && total > 1 {
        lines.push(format!("{failed} of {total} items were not sent."));
    }
    Ok(Reply {
        text: lines.join("\n"),
        failed: failed > 0,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    device: String,
    paths: Vec<String>,
    to: Option<PathBuf>,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
}

async fn get_files(args: GetArgs) -> Result<Reply> {
    ensure!(
        !args.paths.is_empty(),
        "name at least one file or folder to get"
    );
    let dest = match args.to {
        Some(path) => match std::env::current_dir() {
            Ok(cwd) if path.is_relative() => cwd.join(path),
            _ => path,
        },
        None => transfer::folder()?,
    };
    let policy = Policy::of(&args.device).await?;
    for path in &args.paths {
        Policy::folder(policy.as_ref(), path)?;
    }
    let route = route(args.via.as_deref())?;
    let report = sync::get_items(
        &args.device,
        check_port(args.port)?,
        route,
        &args.paths,
        &dest,
    )
    .await?;
    let mut lines = vec![format!(
        "Downloaded from {} over {}, into {}.",
        report.host,
        report.via,
        report.destination.display()
    )];
    for item in &report.items {
        if item.dir {
            lines.push(format!(
                "received folder {} as {} ({})",
                item.remote, item.saved, item.summary
            ));
        } else {
            lines.push(format!(
                "received {} as {} ({})",
                item.remote, item.saved, item.summary
            ));
        }
    }
    Reply::ok(lines.join("\n"))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Push,
    Pull,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncArgs {
    device: String,
    local: PathBuf,
    remote: Option<String>,
    direction: Option<Direction>,
    #[serde(default)]
    delete: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    confirm: bool,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
}

/// How many changes a `sync_folder` answer lists before summing up the rest.
const MAX_EVENTS: usize = 100;

async fn sync_folder(args: SyncArgs) -> Result<Reply> {
    let local = match std::env::current_dir() {
        Ok(cwd) if args.local.is_relative() => cwd.join(&args.local),
        _ => args.local.clone(),
    };
    let policy = Policy::of(&args.device).await?;
    Policy::named_folder(policy.as_ref(), args.remote.as_deref(), "remote")?;
    if args.delete && !args.dry_run {
        Policy::confirm(policy.as_ref(), Action::Delete, args.confirm)?;
    }
    let job = sync::Job {
        delete: args.delete,
        dry_run: args.dry_run,
        exclude: args.exclude,
        ..Default::default()
    };
    let options = sync::Options::new(
        args.device,
        check_port(args.port)?,
        route(args.via.as_deref())?,
        &local,
        args.remote.as_deref(),
        matches!(args.direction, Some(Direction::Pull)),
        job,
    )?;
    sync_reply(sync::once(&options).await?)
}

/// What a sync did, for the agent.
fn sync_reply(report: sync::Report) -> Result<Reply> {
    let mut lines = vec![format!(
        "From {} to {} over {}.",
        report.source, report.destination, report.via
    )];
    let events = &report.done.events;
    lines.extend(events.iter().take(MAX_EVENTS).cloned());
    if events.len() > MAX_EVENTS {
        lines.push(format!("…and {} more changes.", events.len() - MAX_EVENTS));
    }
    lines.extend(report.failed.iter().cloned());
    lines.push(report.summary);
    Ok(Reply {
        text: lines.join("\n"),
        failed: !report.failed.is_empty(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArgs {
    device: String,
    #[serde(default)]
    view_only: bool,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    monitor: Option<u32>,
}

/// Runs `cl connect` as a detached process, as the launcher's Connect does,
/// and waits for it to connect.
async fn start_session(args: SessionArgs) -> Result<Reply> {
    crate::gui::check_display()?;
    let route = route(args.via.as_deref())?;
    let port = check_port(args.port)?;
    let dir = crate::settings::data_dir()?;
    fs::create_dir_all(&dir)?;
    let log_path = dir.join(format!(
        "agent-session-{}.log",
        transfer::safe_name(&args.device)?
    ));
    let log = File::create(&log_path)
        .with_context(|| format!("could not create {}", log_path.display()))?;
    let mut command =
        Command::new(std::env::current_exe().context("cannot find the Computer Link program")?);
    command
        .args(["connect", &args.device, "--profile", "game"])
        .arg(format!("--port={port}"))
        .arg(format!("--via={}", route.as_arg()))
        .env(crate::events::ENV, "1")
        .env("RUST_LOG", "computer_link=info")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if args.view_only {
        command.arg("--view-only");
    }
    if let Some(monitor) = args.monitor {
        command.arg(format!("--monitor={monitor}"));
    }
    launcher::detach(&mut command);
    let mut session = Starting(Some(
        command.spawn().context("could not start the session")?,
    ));

    let deadline = Instant::now() + SESSION_WAIT;
    let outcome = loop {
        let text = fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(crate::events::ChildEvent::SessionConnected {
            host,
            route,
            width,
            height,
            fps,
            audio,
        }) = text
            .lines()
            .filter_map(crate::events::parse_line)
            .find(|e| matches!(e, crate::events::ChildEvent::SessionConnected { .. }))
        {
            let audio_label = if audio { "audio on" } else { "audio off" };
            break Reply::ok(format!(
                "Session window open: connected to {host} over {route}: {width}x{height} at \
                 {fps} fps, {audio_label}. The user controls it; it stays open until they close it."
            ));
        }
        if let Some(status) = session.try_wait()? {
            break match last_problem(&text) {
                Some(why) => Err(anyhow::anyhow!("the session did not start: {why}")),
                None => Err(anyhow::anyhow!(
                    "the session did not start ({status}). See {}",
                    log_path.display()
                )),
            };
        }
        if Instant::now() >= deadline {
            break Reply::ok(format!(
                "Still connecting after {} s. The window opens when it connects; its log is {}",
                SESSION_WAIT.as_secs(),
                log_path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    session.leave();
    outcome
}

/// A session process being started. Dropping it, when the agent cancels, ends
/// the process.
struct Starting(Option<Child>);

impl Starting {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.0.as_mut().map_or(Ok(None), Child::try_wait)
    }

    /// Lets the process run on its own.
    fn leave(mut self) {
        if let Some(mut child) = self.0.take() {
            // Reaps the process when it ends, so it leaves no zombie.
            std::thread::spawn(move || child.wait());
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Why a failed session ended: its last error, or else its last warning.
fn last_problem(log: &str) -> Option<&str> {
    let last = |wanted: &str| {
        log.lines()
            .rev()
            .filter(|line| !crate::events::is_event_line(line))
            .map(crate::gui::split_log_line)
            .find(|(level, msg)| *level == wanted && !msg.trim().is_empty())
            .map(|(_, msg)| msg)
    };
    last("ERROR").or_else(|| last("WARN"))
}

fn open_launcher() -> Result<Reply> {
    let was_open = launcher::is_open()?;
    launcher::open_detached()?;
    if was_open {
        Reply::ok("The Computer Link window was already open. It was brought to the front.")
    } else {
        Reply::ok("Opened the Computer Link window.")
    }
}

/// Whether `path` is Computer Link, for telling its agent registration
/// apart from another server with the same name.
pub fn is_program(path: &Path) -> bool {
    path.file_stem().is_some_and(|stem| stem == crate::PROGRAM)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn handle(message: Value, rt: &tokio::runtime::Runtime) -> Option<Value> {
        rt.block_on(super::handle(message))
    }

    fn request(id: Value, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn initialize_echoes_a_known_protocol_version() {
        for (asked, expected) in [
            ("2025-06-18", "2025-06-18"),
            ("2024-11-05", "2024-11-05"),
            ("2099-01-01", PROTOCOL_VERSIONS[0]),
        ] {
            let reply = handle(
                request(json!(1), "initialize", json!({ "protocolVersion": asked })),
                &rt(),
            )
            .unwrap();
            assert_eq!(reply["id"], 1);
            assert_eq!(reply["result"]["protocolVersion"], expected);
            assert_eq!(reply["result"]["serverInfo"]["name"], NAME);
            assert!(reply["result"]["capabilities"]["tools"].is_object());
        }
    }

    #[test]
    fn notifications_and_responses_get_no_answer() {
        let rt = rt();
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(note, &rt).is_none());
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": {} });
        assert!(handle(response, &rt).is_none());
    }

    #[test]
    fn unknown_methods_and_tools_are_protocol_errors() {
        let rt = rt();
        let reply = handle(request(json!("a"), "resources/list", json!({})), &rt).unwrap();
        assert_eq!(reply["id"], "a");
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
        let reply = handle(
            request(
                json!(2),
                "tools/call",
                json!({ "name": "nope", "arguments": {} }),
            ),
            &rt,
        )
        .unwrap();
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn tools_have_object_schemas() {
        let tools = tools();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "list_devices",
                "send_files",
                "get_files",
                "sync_folder",
                "run_command",
                "launch_app",
                "start_session",
                "open_launcher",
                "list_monitors",
                "start_job",
                "job_status",
                "job_logs",
                "stop_job",
                "pull_job",
                "list_jobs",
                "start_forward",
                "list_forwards",
                "stop_forward",
                "power_device",
            ]
        );
        for tool in tools.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object", "{}", tool["name"]);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert!(tool["description"].as_str().unwrap().len() > 20);
        }
    }

    #[test]
    fn bad_arguments_are_tool_errors() {
        let reply = handle(
            request(
                json!(3),
                "tools/call",
                json!({ "name": "send_files", "arguments": {} }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("invalid arguments"), "{text}");
    }

    #[test]
    fn misspelled_arguments_are_refused() {
        for tool in tools().as_array().unwrap() {
            // The arguments each tool needs, so only the misspelled one is wrong.
            let mut arguments = json!({ "dryRun": true });
            for name in tool["inputSchema"]["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let name = name.as_str().unwrap();
                let schema = &tool["inputSchema"]["properties"][name];
                arguments[name] = match schema["type"].as_str() {
                    _ if schema["enum"].is_array() => schema["enum"][0].clone(),
                    Some("integer") => json!(1),
                    Some("array") => json!(["x"]),
                    _ => json!("x"),
                };
            }
            let params = json!({ "name": tool["name"], "arguments": arguments });
            let reply = handle(request(json!(1), "tools/call", params), &rt()).unwrap();
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("unknown field `dryRun`"), "{text}");
        }
    }

    #[test]
    fn a_missing_file_fails_before_connecting() {
        let reply = handle(
            request(
                json!(4),
                "tools/call",
                json!({
                    "name": "send_files",
                    "arguments": { "device": "nowhere", "paths": ["/no/such/file"] },
                }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("/no/such/file"), "{text}");
    }

    #[test]
    fn a_pull_needs_a_remote_folder() {
        let reply = handle(
            request(
                json!(6),
                "tools/call",
                json!({
                    "name": "sync_folder",
                    "arguments": { "device": "nowhere", "local": "/tmp", "direction": "pull" },
                }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("name the folder on nowhere"), "{text}");
    }

    #[test]
    fn pulling_with_delete_needs_a_dry_run_or_confirmation() {
        let ask = |extra: Value| {
            let mut arguments = json!({ "id": "pc-none", "delete": true });
            arguments
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let params = json!({ "name": "pull_job", "arguments": arguments });
            let reply = handle(request(json!(1), "tools/call", params), &rt()).unwrap();
            assert_eq!(reply["result"]["isError"], true);
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(ask(json!({})).contains("dry_run"));
        // These get as far as looking for the job.
        assert!(ask(json!({ "dry_run": true })).contains("no job"));
        assert!(ask(json!({ "confirm": true })).contains("no job"));
    }

    #[test]
    fn an_empty_command_fails_before_connecting() {
        let reply = handle(
            request(
                json!(5),
                "tools/call",
                json!({
                    "name": "run_command",
                    "arguments": { "device": "nowhere", "command": "   " },
                }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(
            reply["result"]["content"][0]["text"],
            "supply a command to run"
        );
    }

    #[test]
    fn session_logs_ignore_event_lines_and_extract_last_problem() {
        let event = crate::events::format_line(&crate::events::ChildEvent::SessionLanUnavailable)
            .expect("event serializes");
        let log = format!(
            "{event}\n\
             [2026-11-29T01:25:43Z INFO ] pairing over Tailscale\n\
             [2026-11-29T01:25:44Z WARN ] LAN unavailable, using Tailscale\n\
             [2026-11-29T01:25:45Z ERROR] the host refused: busy\n"
        );
        assert_eq!(last_problem(&log), Some("the host refused: busy"));
    }

    #[test]
    fn only_computer_link_programs_count() {
        assert!(is_program(Path::new(
            "/home/u/.local/share/computer-link/bin/computer-link"
        )));
        assert!(is_program(Path::new("computer-link.exe")));
        assert!(!is_program(Path::new("ord.exe")));
        assert!(!is_program(Path::new("/usr/bin/node")));
    }
}
