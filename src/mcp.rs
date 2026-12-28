//! `cl mcp`: a Model Context Protocol server, so coding agents such as Claude
//! Code and Codex can use Computer Link. It speaks JSON-RPC 2.0 over stdin and stdout,
//! one message per line (the MCP stdio transport), and offers the launcher's
//! main actions as tools. Standard output carries only protocol messages;
//! logs go to standard error, which both agents keep in their own logs.
//!
//! The desktop and file tools use Computer Link's authenticated connections. Remote
//! commands use SSH to the selected device's Tailscale IP.

mod launch;
mod log;
mod powershell;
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

use crate::lan::Route;
use crate::{client, computer_use, launcher, monitors, pool, proto, sync, transfer};

/// The name agents list the server under.
pub const NAME: &str = "computer-link";

const STATELESS_VERSION: &str = "2026-07-28";
/// Revisions that use `initialize`, newest first.
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const PROTOCOL_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// How long `start_session` waits for the session to connect. The client
/// gives up on the host after 15 s, and LAN pairing comes first.
const SESSION_WAIT: Duration = Duration::from_secs(25);

const INSTRUCTIONS: &str = "Computer Link connects this computer to the user's own \
devices on their Tailscale tailnet (fast direct LAN + Tailscale fallback). \
Which tool for which job: for multi-step coding or investigation on a linked machine, use T3 Code's \
own `delegate_task(environmentId)` / `t3_thread_handoff`, which gives that machine a full agent. Use \
Computer Link for what T3 does not do: one heavy command that needs a GPU or a lot of memory \
(renders, bakes, Unreal, encodes, builds, test runs, sweeps) through `pool_*`, which queues it behind \
the shared locks and memory guard of both PCs; fast LAN bulk sync (`sync_folder`, `send_files`, \
`get_files`); Wake-on-LAN (`wake_device`); and GUI launch/desktop (`launch_app`, `start_session`, \
`list_monitors`). Use Rubicon's own tools for Rubicon 3D scenes and photos; they send heavy work \
through this same pool. \
Call `pool_status` first for a one-shot overview of devices, hosting, commit, RAM, GPU/VRAM, \
locks, shared mount, WoL availability, and active jobs (or `list_devices` for tailnet only). \
For anything longer than ~20 s: `pool_submit` with `out` set to a local folder, then run the \
returned `wait_command` (`cl pool wait <run_id> --json`) as a background shell command. It ends \
when the job does, which notifies the agent, and prints absolute result paths plus ready Markdown \
image tags. `pool_wait` does the same in calls of at most 540 s; `pool_jobs` shows every job with \
its owner; `pool_logs` and `pool_cancel` take the `run_id`. Give jobs a `timeout_seconds`, and \
pass `owner` (your thread's title) so other agents can tell whose job it is; never cancel a job \
that is not yours. \
Rendering, baking and Unreal jobs sent to `auto` wait for a remote worker and never run on a \
low-memory local machine; pick `local` explicitly to override. \
Single Blender jobs may be delegated through `pool_run` / `pool_submit`, but Blender jobs cannot \
be pooled or fanned out across machines with `pool_map` or pipeline `map` stages. \
Builds, test suites, renders, bakes and encodes go through `pool_submit` even when they look short: \
`run_command` takes no lock and other agents can't see it. \
While a job runs, don't sleep or poll `pool_jobs`; the wait command tells you when it ends. \
For PowerShell on Windows pass `shell: \"powershell\"` and the bare script to `run_command`, never \
`powershell -Command \"...\"`. For a script file on this computer pass `script_file`. Python on Windows is \
`py -3`; `python` there is usually only the Microsoft Store shortcut. \
When a device refuses the SSH login, don't guess account names or look for keys: tell the user. \
`send_files` supports `create_dirs: true`. \
`start_session` opens a desktop window the user watches and controls.";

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

fn mcp_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(8)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
}

fn run() -> Result<()> {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    // Lazily created on the first `tools/call` so idle MCP server processes
    // (after `initialize` and `tools/list`) keep only the main stdin thread
    // with zero Tokio worker threads or reactor allocations.
    let mut runtime: Option<tokio::runtime::Runtime> = None;
    let running = Running::default();
    let mut legacy_client = None;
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
        let pending = log::request(&message, &mut legacy_client);
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("notifications/cancelled") {
            let id = message["params"]["requestId"].to_string();
            if let Some(cancel) = lock(&running).remove(&id) {
                let _ = cancel.send(());
            }
        } else if method == Some("tools/call") {
            // A call can take minutes (sending a large file), so spawn it on
            // the lazy runtime while other requests keep being answered.
            let rt = match runtime.as_ref() {
                Some(rt) => rt,
                None => runtime.insert(mcp_runtime()?),
            };
            let (out, running) = (out.clone(), running.clone());
            // Registered here, so a cancellation on the next line finds it.
            let id = message["id"].to_string();
            let (cancel, cancelled) = oneshot::channel();
            lock(&running).insert(id.clone(), cancel);
            rt.spawn(async move {
                answer(message, pending, cancelled, &out).await;
                lock(&running).remove(&id);
            });
        } else if let Some(reply) = handle_sync(&message) {
            if let Some(pending) = pending {
                pending.answered(&reply);
            }
            send(&out, &reply);
        }
    }
    for (_, cancel) in lock(&running).drain() {
        let _ = cancel.send(());
    }
    if let Some(rt) = runtime {
        rt.block_on(computer_use::end());
        rt.shutdown_timeout(Duration::from_millis(200));
    }
    // The client closed stdin, which is how MCP clients shut a server down.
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

enum ParsedMessage<'a> {
    Reply(Option<Value>),
    Call {
        id: Value,
        params: &'a Value,
        stateless: bool,
    },
}

fn parse_message(message: &Value) -> ParsedMessage<'_> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response or a batch. This server sends no requests, and MCP
        // dropped batches in 2025-06-18.
        return ParsedMessage::Reply(
            message
                .get("id")
                .is_none()
                .then(|| failure(Value::Null, INVALID_REQUEST, "expected a JSON-RPC request")),
        );
    };
    // Notifications (`notifications/initialized`, `notifications/cancelled`)
    // need no answer.
    let Some(id) = message.get("id").cloned() else {
        return ParsedMessage::Reply(None);
    };
    let params = &message["params"];
    let meta = &params["_meta"];
    let stateless = match meta.get(PROTOCOL_VERSION_META).map(Value::as_str) {
        Some(Some(STATELESS_VERSION)) if meta[CLIENT_CAPABILITIES_META].is_object() => true,
        Some(Some(STATELESS_VERSION)) => {
            return ParsedMessage::Reply(Some(failure(
                id,
                INVALID_PARAMS,
                "clientCapabilities must be an object",
            )));
        }
        Some(Some(version)) if !LEGACY_VERSIONS.contains(&version) => {
            let mut reply = failure(
                id,
                UNSUPPORTED_PROTOCOL_VERSION,
                "Unsupported protocol version",
            );
            reply["error"]["data"] =
                json!({ "supported": supported_versions(), "requested": version });
            return ParsedMessage::Reply(Some(reply));
        }
        Some(None) => {
            return ParsedMessage::Reply(Some(failure(
                id,
                INVALID_PARAMS,
                "protocolVersion must be a string",
            )));
        }
        _ => method == "server/discover",
    };
    if method == "tools/call" {
        return ParsedMessage::Call {
            id,
            params,
            stateless,
        };
    }
    let result = match method {
        "server/discover" => Ok(json!({
            "supportedVersions": supported_versions(),
            "capabilities": capabilities(),
            "instructions": instructions(),
        })),
        "initialize" if !stateless => Ok(initialize(params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "resources/list" => Ok(json!({ "resources": [] })),
        "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
        _ => Err((METHOD_NOT_FOUND, format!("unknown method `{method}`"))),
    };
    ParsedMessage::Reply(Some(format_reply(id, method, stateless, result)))
}

fn format_reply(
    id: Value,
    method: &str,
    stateless: bool,
    result: std::result::Result<Value, (i64, String)>,
) -> Value {
    match result {
        Ok(mut result) => {
            if stateless {
                result["resultType"] = "complete".into();
                result["_meta"][SERVER_INFO_META] = server_info();
                if matches!(method, "server/discover" | "tools/list") {
                    // These responses carry cache metadata even when caching is disabled.
                    result["ttlMs"] = 0.into();
                    result["cacheScope"] = "private".into();
                }
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        Err((code, why)) => failure(id, code, why),
    }
}

/// Synchronously answers any non-`tools/call` MCP message without requiring a
/// Tokio runtime.
fn handle_sync(message: &Value) -> Option<Value> {
    match parse_message(message) {
        ParsedMessage::Reply(reply) => reply,
        ParsedMessage::Call { id, .. } => Some(failure(
            id,
            INVALID_REQUEST,
            "tools/call must be dispatched asynchronously",
        )),
    }
}

/// Answers one message, or returns `None` for notifications and responses.
async fn handle(message: Value) -> Option<Value> {
    match parse_message(&message) {
        ParsedMessage::Reply(reply) => reply,
        ParsedMessage::Call {
            id,
            params,
            stateless,
        } => {
            let result = call(params).await;
            Some(format_reply(id, "tools/call", stateless, result))
        }
    }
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
    let version = LEGACY_VERSIONS
        .iter()
        .find(|v| Some(**v) == asked)
        .unwrap_or(&LEGACY_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": capabilities(),
        "serverInfo": server_info(),
        "instructions": instructions(),
    })
}

fn instructions() -> String {
    [INSTRUCTIONS, computer_use::INSTRUCTIONS].concat()
}

fn supported_versions() -> Vec<&'static str> {
    std::iter::once(STATELESS_VERSION)
        .chain(LEGACY_VERSIONS.iter().copied())
        .collect()
}

fn capabilities() -> Value {
    json!({ "tools": { "listChanged": false } })
}

fn server_info() -> Value {
    json!({
        "name": NAME,
        "title": "Computer Link",
        "version": env!("COMPUTER_LINK_VERSION"),
    })
}

pub(crate) fn port_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": 65535,
        "description": format!("The host's Computer Link port. Defaults to {}.", proto::DEFAULT_PORT),
    })
}

/// The name of one of the user's devices, and where it would be hosting.
pub(crate) async fn host_address(
    device: &str,
    port: u16,
) -> Result<(String, std::net::SocketAddr)> {
    let status = crate::tailnet::status().await?;
    let (ip, node) = ssh::find(&status, device).or_else(|orig_err| {
        crate::pool::resolve_worker_device(device)
            .and_then(|alias| ssh::find(&status, &alias).ok())
            .ok_or(orig_err)
    })?;
    let name = node.host_name.clone();
    Ok((name, (ip, check_port(port)?).into()))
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
        "enum": ["auto", "lan", "local-wifi", "tailscale"],
        "description": "auto (the default) prefers a shared LAN when available and falls back \
            to Tailscale; lan and local-wifi require a shared LAN; tailscale connects over Tailscale.",
    })
}

fn route(via: Option<&str>) -> Result<Route> {
    match via {
        None => Ok(Route::Auto),
        Some(via) => Route::from_arg(via).with_context(|| {
            format!("via must be auto, lan, local-wifi or tailscale, not `{via}`")
        }),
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
                this computer run, so mismatched versions are easy to spot.",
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
                        "description": "Folder on the device to save into. `~` and relative paths \
                            start at its home folder. Defaults to its received-files folder. \
                            Set `create_dirs: true` to create missing folders automatically.",
                    },
                    "create_dirs": {
                        "type": "boolean",
                        "description": "Create the remote `to` folder over SSH if it does not exist yet.",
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
            "description": "Run a quick non-interactive command or a script on one of your \
                Tailscale devices over SSH: look something up, read a log, run a check. Not for \
                builds, test suites, renders or encodes: those go through `pool_submit`, which \
                takes the shared locks. Supply `command` in the remote shell's syntax, or \
                `script_file`. Returns the exit code, stdout, stderr, and output truncation \
                flags. Long output keeps its start and end, and a command that times out returns \
                what it printed so far and keeps running. Never opens windows on the remote \
                desktop; use `launch_app` for a GUI app. If the login is refused, tell the user \
                instead of trying other account names.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": device_schema(),
                    "command": { "type": "string", "minLength": 1 },
                    "script_file": {
                        "type": "string",
                        "description": "Absolute path of a .ps1, .sh or .bash script on this \
                            computer to run there instead of `command`. Any length; nothing to \
                            copy first.",
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory on the remote device.",
                    },
                    "shell": {
                        "type": "string",
                        "enum": ["default", "powershell", "cmd", "bash", "sh"],
                        "description": "Optional remote shell. For PowerShell on Windows use `powershell` \
                            with the bare script as `command`: quotes, pipes and `$variables` \
                            arrive unchanged. Windows defaults to cmd.exe.",
                    },
                    "user": { "type": "string", "description": "Optional SSH login: the account's name on that device. Defaults to the one saved for it in Computer Link's Terminal, or else the SSH client's configured user." },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535,
                              "description": "Optional SSH port. Defaults to the SSH client's configured port (normally 22)." },
                    "via": via_schema(),
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": ssh::MAX_TIMEOUT,
                                         "default": ssh::DEFAULT_TIMEOUT },
                },
                "required": ["device"],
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
        {
            "name": "wake_device",
            "title": "Wake a sleeping computer",
            "description": "Send a non-destructive Wake-on-LAN magic packet to wake a sleeping \
                computer (for example, an unreachable T3 Code linked environment). Uses the MAC \
                address and relay saved in Computer Link's Power dialog when `mac` is omitted, \
                and can optionally wait until Tailscale reports the device online.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": {
                        "type": "string",
                        "description": "Device name from list_devices / pool_status. Required when \
                            `mac` is omitted or `wait_online_seconds` is set.",
                    },
                    "mac": {
                        "type": "string",
                        "description": "Optional MAC address (e.g. 00:11:22:33:44:55). Overrides \
                            any MAC saved in Computer Link.",
                    },
                    "via": {
                        "type": "string",
                        "description": "Optional online relay host on the target's LAN. Omit to \
                            broadcast from this computer (or use the saved relay).",
                    },
                    "port": port_schema(),
                    "wait_online_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 180,
                        "description": "Optional seconds to wait until Tailscale reports `device` online.",
                    },
                },
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": true,
            },
        },
    ]);
    tools.as_array_mut().unwrap().extend(pool_tools());
    tools.as_array_mut().unwrap().extend(computer_use::tools());
    for tool in tools.as_array_mut().into_iter().flatten() {
        tool["inputSchema"]["additionalProperties"] = false.into();
    }
    tools
}

fn pool_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "pool_status",
            "title": "Inspect compute pool",
            "description": "One-shot overview of this computer and all enabled Computer Link compute \
                peers: hosting state, commit, direct/relay path, Wake-on-LAN availability, CPU threads, \
                free/effective/reserved RAM, GPU/VRAM, load-guard state (warning/holding/acting + last action), \
                running/waiting jobs with owner & priority, grouped non-pool heavy processes (report-only), \
                shared mount path, and excluded devices.",
            "inputSchema": {
                "type": "object",
                "properties": {},
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_watch",
            "title": "Wait for load-guard alert",
            "description": "Block quietly until a memory/load-guard alert occurs on either PC \
                (low RAM warning/action, pool job paused, unlocked heavy non-pool processes, or \
                queue backlog), or until `timeout_seconds` elapses. Avoids manual polling loops.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 540, "default": 120 },
                },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_run",
            "title": "Run command on compute pool",
            "description": "Run a command synchronously on the best available machine (`auto`, `local`, \
                or a peer name) with optional workspace sync (`sync_in`, `exclude`, `sync_delete`, `out`, \
                `shared_dir`) and lock-lane routing. Returns exit code, bounded stdout/stderr, the failure reason \
                (`error`), absolute `out_files` and `markdown_images`. Output is kept per run, so two jobs with \
                the same `job` name never mix results; `{in}` stays between runs for incremental syncs. \
                For jobs longer than ~20 s, prefer `pool_submit` + `pool_wait`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "target": { "type": "string", "default": "auto" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false,
                        "description": "Also compare inputs by SHA-256, so an edit that keeps a file's size and time is still sent." },
                    "out": { "type": "string", "description": "Local folder for the results. `pool_submit` remembers it, so `pool_wait` collects into it without being told again." },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800,
                        "description": "How long the job may wait in the queue for a busy lock or for memory. Default 300 for pool_run, 86400 for pool_submit." },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800,
                        "description": "Time limit for the command itself. When it passes, the whole process tree is ended and the job reports `timed_out` (exit 124)." },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "auto" },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "kind": { "type": "string", "description": "compute, build, test, media, render, encode, bake or unreal. With target `auto`, render, bake and unreal jobs wait for a remote worker and never fall back to a low-memory local machine." },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                    "reserve_ram_mib": { "type": "integer", "minimum": 0 },
                    "reserve_vram_mib": { "type": "integer", "minimum": 0 },
                    "memory_limit_mib": { "type": "integer", "minimum": 0 },
                    "priority": { "type": "integer", "minimum": 0, "maximum": 100 },
                    "owner": { "type": "string", "description": "Who is starting the job, shown in pool_jobs and pool_status. Pass your thread's title; defaults to $CL_JOB_OWNER or the user name." },
                    "whole_gpu": { "type": "boolean", "default": false, "description": "Keep every other GPU job off the card while this one runs. Off by default, also for Unreal." },
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_submit",
            "title": "Submit detached async compute job",
            "description": "Stage inputs and launch a detached background job on `auto`, `local`, or a \
                pool peer (returns immediately with a `run_id`). Survives SSH drops and tool timeouts; \
                check progress with `pool_jobs` / `pool_logs`, collect outputs with `pool_wait`, or stop with `pool_cancel`. \
                The reply's `wait_command` is the shell command that waits for the job and collects its results; \
                run it in the background to be told when the job ends.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "target": { "type": "string", "default": "auto" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false,
                        "description": "Also compare inputs by SHA-256, so an edit that keeps a file's size and time is still sent." },
                    "out": { "type": "string", "description": "Local folder for the results. `pool_submit` remembers it, so `pool_wait` collects into it without being told again." },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800,
                        "description": "How long the job may wait in the queue for a busy lock or for memory. Default 300 for pool_run, 86400 for pool_submit." },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800,
                        "description": "Time limit for the command itself. When it passes, the whole process tree is ended and the job reports `timed_out` (exit 124)." },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "auto" },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "kind": { "type": "string", "description": "compute, build, test, media, render, encode, bake or unreal. With target `auto`, render, bake and unreal jobs wait for a remote worker and never fall back to a low-memory local machine." },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                    "reserve_ram_mib": { "type": "integer", "minimum": 0 },
                    "reserve_vram_mib": { "type": "integer", "minimum": 0 },
                    "memory_limit_mib": { "type": "integer", "minimum": 0 },
                    "priority": { "type": "integer", "minimum": 0, "maximum": 100 },
                    "owner": { "type": "string", "description": "Who is starting the job, shown in pool_jobs and pool_status. Pass your thread's title; defaults to $CL_JOB_OWNER or the user name." },
                    "whole_gpu": { "type": "boolean", "default": false, "description": "Keep every other GPU job off the card while this one runs. Off by default, also for Unreal." },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_jobs",
            "title": "List detached pool jobs",
            "description": "List active (running, waiting, queued) and recent detached pool jobs across this computer \
                and online pool peers. Each job shows who started it (`owner`), a readable `label`, its command, \
                the reason it failed (`error`), and, once its results are on this computer, the absolute `out_dir`, \
                `out_files` and ready-to-paste `markdown_images`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 },
                },
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_logs",
            "title": "Read detached pool job logs",
            "description": "Read the latest bounded log lines for a detached pool job by `run_id`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "description": "Optional machine hint (`local` or peer name)." },
                    "tail": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 80 },
                },
                "required": ["run_id"],
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_wait",
            "title": "Wait for detached pool job",
            "description": "Wait up to `timeout_seconds` (at most 540) for a detached `run_id` to finish, \
                pull `{out}` into `out` (or the folder given to `pool_submit`), and return status, exit code, the \
                failure reason (`error`), absolute `out_files`, ready-to-paste `markdown_images`, and the log tail. \
                Results of a failed job are collected too. `timed_out: true` means the job is still going: call \
                again. For a long job, prefer running `cl pool wait <run_id> --json` as a background shell \
                command, which ends, and so notifies the agent, when the job does.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "description": "Optional machine hint (`local` or peer name)." },
                    "out": { "type": "string", "description": "Local folder to pull `{out}` into. Defaults to the `out` given to `pool_submit`." },
                    "via": via_schema(),
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 540, "default": 120 },
                    "poll_ms": { "type": "integer", "minimum": 200, "maximum": 10000, "default": 2000 },
                },
                "required": ["run_id"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_cancel",
            "title": "Cancel detached pool job",
            "description": "Cancel a running, waiting or queued pool job by `run_id`. A `job` name works only when \
                exactly one live run has it; otherwise nothing is cancelled and the matching runs are returned with \
                their owners, so another agent's job is never stopped by accident.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "minLength": 1, "description": "`run_id` or `job` name to cancel." },
                },
                "required": ["target"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "pool_map",
            "title": "Parallel work-stealing map across machines",
            "description": "Fan out a non-Blender command template over items, a file, a glob, or a numeric \
                range across enabled pool machines using dynamic work-stealing. Supports `{item}`, \
                `{item_stem}`, `{items_csv}`, `{chunk}`, `{in}`, `{out}`, `{shared}`, `{mount}`. \
                Blender jobs cannot be pooled across machines; delegate single Blender jobs with \
                `pool_run` or `pool_submit` instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "items": { "type": "array", "items": { "type": "string" } },
                    "items_file": { "type": "string" },
                    "glob": { "type": "string" },
                    "range": { "type": "string" },
                    "chunk_size": { "type": "integer", "minimum": 1, "default": 1 },
                    "split": { "type": "boolean", "default": true },
                    "room_workers": { "type": "integer", "minimum": 1, "maximum": 4, "default": 2 },
                    "gpu_slots": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                    "lock": { "type": "string", "enum": ["auto", "cpu", "gpu", "none"], "default": "cpu" },
                    "via": via_schema(),
                    "job": { "type": "string" },
                    "sync_in": { "type": "array", "items": { "type": "string" } },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } },
                    "sync_delete": { "type": "boolean", "default": false },
                    "checksum": { "type": "boolean", "default": false },
                    "wait_seconds": { "type": "integer", "minimum": 1, "maximum": 604800, "default": 300 },
                    "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 604800, "description": "Time limit per chunk." },
                    "out": { "type": "string" },
                    "shared_dir": { "type": "string" },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "kind": { "type": "string" },
                    "py_env": { "type": "string" },
                    "py_deps": { "type": "array", "items": { "type": "string" } },
                    "retries": { "type": "integer", "minimum": 0, "maximum": 5, "default": 0 },
                    "fail_fast": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["command"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
        json!({
            "name": "pool_pipeline",
            "title": "Run parallel DAG pipeline across machines",
            "description": "Execute a multi-stage parallel DAG pipeline across enabled pool \
                machines. Each task declares `id`, `cmd`, optional `after` dependencies, and \
                optional `map`/`map_range`/`map_glob` fan-out (Blender tasks may run as single \
                tasks, not `map` fan-out stages).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pipeline": { "type": "object" },
                    "via": via_schema(),
                    "dry_run": { "type": "boolean", "default": false },
                },
                "required": ["pipeline"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
        }),
    ]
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
    if let Some(answer) = computer_use::call(name, args.clone()).await {
        return Ok(json!({ "content": answer.content, "isError": answer.failed }));
    }
    let outcome = match name {
        "list_devices" => with(args, list_devices).await,
        "send_files" => with(args, send_files).await,
        "get_files" => with(args, get_files).await,
        "sync_folder" => with(args, sync_folder).await,
        "run_command" => with(args, ssh::run).await,
        "launch_app" => with(args, launch::run).await,
        "start_session" => with(args, start_session).await,
        "open_launcher" => parse(args).and_then(|NoArgs {}| open_launcher()),
        "list_monitors" => with(args, list_monitors).await,
        "wake_device" => with(args, wake_device).await,
        "pool_status" => with(args, pool_status_tool).await,
        "pool_watch" => with(args, pool_watch_tool).await,
        "pool_run" => with(args, pool_run_tool).await,
        "pool_submit" => with(args, pool_submit_tool).await,
        "pool_jobs" => with(args, pool_jobs_tool).await,
        "pool_logs" => with(args, pool_logs_tool).await,
        "pool_wait" => with(args, pool_wait_tool).await,
        "pool_cancel" => with(args, pool_cancel_tool).await,
        "pool_map" => with(args, pool_map_tool).await,
        "pool_pipeline" => with(args, pool_pipeline_tool).await,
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

    /// Answers with compact JSON: agents pay for indentation in tokens.
    fn json(value: &impl serde::Serialize, failed: bool) -> Result<Self> {
        Ok(Self {
            text: serde_json::to_string(value)?,
            failed,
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
    Reply::json(&client::devices_json(devices), false)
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
    Reply::json(&snap.to_json(), false)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    device: String,
    paths: Vec<PathBuf>,
    #[serde(alias = "dest", alias = "destination")]
    to: Option<String>,
    #[serde(default)]
    create_dirs: bool,
    #[serde(default)]
    verify: bool,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
}

async fn ensure_remote_dir_over_ssh(
    device: &str,
    remote_dir: &str,
    via: Option<&str>,
) -> Result<()> {
    let alias = crate::pool::resolve_worker_device(device);
    let os = crate::tailnet::status()
        .await
        .ok()
        .and_then(|st| {
            st.hosts()
                .find(|n| {
                    n.matches_name(device) || alias.as_deref().is_some_and(|a| n.matches_name(a))
                })
                .map(|n| n.os.clone())
        })
        .or_else(|| {
            crate::lan::saved::find_host(device)
                .or_else(|| alias.as_deref().and_then(crate::lan::saved::find_host))
                .map(|h| h.os.clone())
        })
        .unwrap_or_else(|| "linux".to_owned());
    let command = ssh::mkdir_command(&os, remote_dir)?;
    let reply = ssh::run(ssh::Args {
        device: device.to_owned(),
        command: Some(command),
        script_file: None,
        user: None,
        port: None,
        via: via.map(str::to_owned),
        cwd: None,
        shell: None,
        timeout_seconds: Some(20),
    })
    .await?;
    ensure!(
        !reply.failed,
        "could not create remote folder `{remote_dir}` on {device}: {}",
        reply.text
    );
    Ok(())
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
    let route = route(args.via.as_deref())?;
    let port = check_port(args.port)?;
    let mut lines = Vec::new();
    let mut failed = 0;
    if !files.is_empty() {
        let mut target =
            match transfer::Target::connect(&args.device, port, args.to.clone(), route).await {
                Ok(target) => target,
                Err(err)
                    if args.create_dirs
                        && args.to.as_deref().is_some_and(|s| !s.trim().is_empty())
                        && format!("{err:#}").contains("there is no folder") =>
                {
                    ensure_remote_dir_over_ssh(
                        &args.device,
                        args.to.as_deref().unwrap(),
                        args.via.as_deref(),
                    )
                    .await?;
                    transfer::Target::connect(&args.device, port, args.to.clone(), route).await?
                }
                Err(err) => return Err(err),
            };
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
    if args.create_dirs
        && !dirs.is_empty()
        && let Some(to) = args.to.as_deref().filter(|s| !s.trim().is_empty())
    {
        ensure_remote_dir_over_ssh(&args.device, to, args.via.as_deref()).await?;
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
    #[serde(alias = "dest", alias = "destination")]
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
    let report = sync::once(&options).await?;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeArgs {
    device: Option<String>,
    mac: Option<String>,
    via: Option<String>,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    wait_online_seconds: u64,
}

async fn wake_device(args: WakeArgs) -> Result<Reply> {
    let port = check_port(args.port)?;
    ensure!(
        args.wait_online_seconds <= 180,
        "wait_online_seconds must be between 0 and 180"
    );
    let device_name = args
        .device
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    ensure!(
        device_name.is_some() || args.mac.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "supply either `device` (with a saved MAC in Computer Link) or `mac`"
    );

    let mut keys: Vec<String> = Vec::new();
    let mut already_online = false;
    let device_alias = device_name.and_then(crate::pool::resolve_worker_device);
    if let Some(name) = device_name {
        keys.push(name.to_owned());
        if let Some(alias) = &device_alias {
            keys.push(alias.clone());
        }
        if let Ok(st) = crate::tailnet::status().await
            && let Some(node) = st.hosts().find(|n| {
                n.matches_name(name) || device_alias.as_deref().is_some_and(|a| n.matches_name(a))
            })
        {
            already_online = node.online;
            if !node.id.is_empty() {
                keys.push(node.id.clone());
            }
            if !node.dns().is_empty() {
                keys.push(node.dns().to_owned());
            }
            keys.push(node.short_name().to_owned());
        }
    }
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let saved = crate::settings::find_saved_wake(&key_refs);

    let mac_str = args
        .mac
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| saved.as_ref().map(|s| s.mac.clone()))
        .with_context(|| {
            let label = device_name.unwrap_or("that computer");
            format!(
                "Wake-on-LAN isn't set up for {label}. Pass `mac` or save its MAC address \
                 in Computer Link's Power dialog first."
            )
        })?;
    let mac = crate::power::parse_mac(&mac_str)?;
    let relay = args
        .via
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            saved
                .as_ref()
                .map(|s| s.relay.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    let relay_port = saved
        .as_ref()
        .map(|s| s.port)
        .filter(|&p| p != 0)
        .unwrap_or(port);
    let message =
        crate::power::request(relay.as_deref(), relay_port, proto::Power::Wake { mac }).await?;

    let mut online = already_online;
    if args.wait_online_seconds > 0
        && let Some(name) = device_name
        && !online
    {
        let deadline = Instant::now() + Duration::from_secs(args.wait_online_seconds);
        while Instant::now() < deadline {
            if let Ok(st) = crate::tailnet::status().await
                && st
                    .hosts()
                    .find(|n| {
                        n.matches_name(name)
                            || device_alias.as_deref().is_some_and(|a| n.matches_name(a))
                    })
                    .is_some_and(|n| n.online)
            {
                online = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    Reply::json(
        &json!({
            "device": device_name,
            "mac": mac_str,
            "via": relay,
            "message": message,
            "online": online,
        }),
        false,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolRunToolArgs {
    command: Vec<String>,
    target: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    lock: Option<String>,
    gpu_slots: Option<u8>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    reserve_ram_mib: Option<u64>,
    reserve_vram_mib: Option<u64>,
    memory_limit_mib: Option<u64>,
    priority: Option<u8>,
    owner: Option<String>,
    #[serde(default)]
    whole_gpu: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolSubmitToolArgs {
    command: Vec<String>,
    target: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    lock: Option<String>,
    gpu_slots: Option<u8>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    reserve_ram_mib: Option<u64>,
    reserve_vram_mib: Option<u64>,
    memory_limit_mib: Option<u64>,
    priority: Option<u8>,
    owner: Option<String>,
    #[serde(default)]
    whole_gpu: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolWatchToolArgs {
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolJobsToolArgs {
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolLogsToolArgs {
    run_id: String,
    target: Option<String>,
    tail: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolWaitToolArgs {
    run_id: String,
    target: Option<String>,
    out: Option<PathBuf>,
    via: Option<String>,
    timeout_seconds: Option<u64>,
    poll_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolCancelToolArgs {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolMapToolArgs {
    command: Vec<String>,
    #[serde(default)]
    items: Vec<String>,
    items_file: Option<String>,
    glob: Option<String>,
    range: Option<String>,
    chunk_size: Option<usize>,
    split: Option<bool>,
    room_workers: Option<usize>,
    gpu_slots: Option<u8>,
    lock: Option<String>,
    via: Option<String>,
    job: Option<String>,
    #[serde(default)]
    sync_in: Vec<PathBuf>,
    #[serde(default)]
    files: Vec<PathBuf>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    sync_delete: bool,
    #[serde(default)]
    checksum: bool,
    wait_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
    out: Option<PathBuf>,
    shared_dir: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    kind: Option<String>,
    py_env: Option<String>,
    #[serde(default)]
    py_deps: Vec<String>,
    #[serde(default)]
    retries: u32,
    #[serde(default)]
    fail_fast: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolPipelineToolArgs {
    pipeline: Value,
    via: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn pool_status_tool(_args: NoArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let status = pool::gather_status(&cfg).await;
    Reply::json(&status, false)
}

async fn pool_watch_tool(args: PoolWatchToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let timeout = Duration::from_secs(args.timeout_seconds.unwrap_or(120).clamp(1, 540));
    let alert = pool::guard::watch_alerts(&cfg, timeout).await;
    Reply::json(&alert, false)
}

async fn pool_run_tool(args: PoolRunToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Auto,
    };
    let opts = pool::exec::RunOptions {
        target: args.target.unwrap_or_else(|| "auto".to_owned()),
        via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.exclude,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env: args.env,
        lock,
        gpu_slots: args.gpu_slots.unwrap_or(1),
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args
            .wait_seconds
            .unwrap_or(pool::exec::RUN_WAIT_SECS)
            .clamp(1, 604_800),
        timeout_secs: args.timeout_seconds,
        local_min_free_mib: cfg.local_min_free_mib,
        reserve_ram_mib: args.reserve_ram_mib,
        reserve_vram_mib: args.reserve_vram_mib,
        memory_limit_mib: args.memory_limit_mib,
        priority: args.priority,
        owner: args.owner,
        whole_gpu: args.whole_gpu,
        keep_remote: false,
        dry_run: args.dry_run,
        capture_output: true,
        command: args.command,
    };
    let rep = pool::exec::run_single(&cfg, opts).await?;
    Reply::json(&rep, rep.exit_code != 0)
}

async fn pool_submit_tool(args: PoolSubmitToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Auto,
    };
    let opts = pool::exec::RunOptions {
        target: args.target.unwrap_or_else(|| "auto".to_owned()),
        via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.exclude,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env: args.env,
        lock,
        gpu_slots: args.gpu_slots.unwrap_or(1),
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args
            .wait_seconds
            .unwrap_or(pool::exec::SUBMIT_WAIT_SECS)
            .clamp(1, 604_800),
        timeout_secs: args.timeout_seconds,
        local_min_free_mib: cfg.local_min_free_mib,
        reserve_ram_mib: args.reserve_ram_mib,
        reserve_vram_mib: args.reserve_vram_mib,
        memory_limit_mib: args.memory_limit_mib,
        priority: args.priority,
        owner: args.owner,
        whole_gpu: args.whole_gpu,
        keep_remote: true,
        dry_run: false,
        capture_output: true,
        command: args.command,
    };
    let rep = pool::jobs::submit(&cfg, opts).await?;
    Reply::json(&rep, false)
}

async fn pool_jobs_tool(args: PoolJobsToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::list_jobs(&cfg, args.limit.unwrap_or(20)).await?;
    Reply::json(&rep, false)
}

async fn pool_logs_tool(args: PoolLogsToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::job_logs(
        &cfg,
        &args.run_id,
        args.target.as_deref(),
        args.tail.unwrap_or(80).clamp(1, 1000),
    )
    .await?;
    Reply::json(&rep, false)
}

async fn pool_wait_tool(args: PoolWaitToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let timeout = args.timeout_seconds.unwrap_or(120).clamp(1, 540);
    let poll_ms = args.poll_ms.unwrap_or(2000).clamp(200, 10_000);
    let rep = pool::jobs::wait_job(
        &cfg,
        &args.run_id,
        args.target.as_deref(),
        args.out.as_deref(),
        via,
        timeout,
        poll_ms,
    )
    .await?;
    let failed = !rep.timed_out && rep.exit_code != Some(0);
    Reply::json(&rep, failed)
}

async fn pool_cancel_tool(args: PoolCancelToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let rep = pool::jobs::cancel_job(&cfg, &args.target).await?;
    Reply::json(&rep, rep.canceled.is_empty() || rep.ambiguous)
}

async fn pool_map_tool(args: PoolMapToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?,
        None => Route::Auto,
    };
    let lock = match args.lock.as_deref() {
        Some(v) => pool::LockMode::parse(v)?,
        None => pool::LockMode::Cpu,
    };
    let items = pool::exec::expand_item_list(
        &args.items,
        args.items_file.as_deref(),
        args.glob.as_deref(),
        args.range.as_deref(),
    )?;
    let opts = pool::exec::MapOptions {
        items,
        chunk_size: args.chunk_size.unwrap_or(1),
        split: args.split.unwrap_or(true),
        room_workers: args.room_workers.unwrap_or(2),
        gpu_slots: args.gpu_slots.unwrap_or(1),
        lock,
        via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.exclude,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env: args.env,
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        retries: args.retries,
        fail_fast: args.fail_fast,
        wait_secs: args.wait_seconds.unwrap_or(300).clamp(1, 604_800),
        timeout_secs: args.timeout_seconds,
        local_min_free_mib: cfg.local_min_free_mib,
        keep_remote: false,
        dry_run: args.dry_run,
        capture_output: true,
        command: args.command,
    };
    let rep = pool::exec::run_map(&cfg, opts).await?;
    Reply::json(&rep, !rep.ok)
}

async fn pool_pipeline_tool(args: PoolPipelineToolArgs) -> Result<Reply> {
    let cfg = pool::PoolConfig::load()?;
    let via = match args.via.as_deref() {
        Some(v) => Some(Route::from_arg(v).with_context(|| format!("invalid via `{v}`"))?),
        None => None,
    };
    let spec: pool::dag::PipelineSpec =
        serde_json::from_value(args.pipeline).context("invalid pipeline specification")?;
    let rep = pool::dag::run_pipeline(&cfg, spec, args.dry_run, via, true).await?;
    Reply::json(&rep, !rep.ok)
}

/// Whether `path` is Computer Link, for telling its agent registration
/// apart from another server with the same name.
/// Cargo's builds of the library and its tests (`computer_link`, or
/// `computer_link-<hash>` under `deps`) count too: an agent pointed at one
/// while testing would otherwise keep it, as a server `cl config` leaves alone.
/// The agents using `cl mcp` on this computer and their newest calls.
pub fn activity() -> proto::AgentActivity {
    log::activity()
}

pub fn is_program(path: &Path) -> bool {
    let path = path.to_string_lossy();
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    let crate_name = crate::PROGRAM.replace('-', "_");
    stem == crate::PROGRAM
        || stem
            .strip_prefix(crate_name.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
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
    fn json_replies_are_compact_and_keep_every_field() {
        let value = json!({
            "name": "two\nlines",
            "missing": null,
            "empty": [],
            "nested": { "list": [1, { "a": true }] },
        });
        for failed in [false, true] {
            let reply = Reply::json(&value, failed).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&reply.text).unwrap(), value);
            assert!(!reply.text.contains('\n'), "{}", reply.text);
            assert_eq!(reply.failed, failed);
        }
    }

    #[test]
    fn initialize_echoes_a_known_protocol_version() {
        for (asked, expected) in [
            ("2025-06-18", "2025-06-18"),
            ("2024-11-05", "2024-11-05"),
            (STATELESS_VERSION, "2025-11-25"),
            ("2099-01-01", LEGACY_VERSIONS[0]),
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
            assert!(reply["result"].get("resultType").is_none());
        }
    }

    #[test]
    fn discovery_advertises_modern_mcp_before_initialize() {
        let reply = handle(
            request(
                json!("discover-1"),
                "server/discover",
                json!({ "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
                    "io.modelcontextprotocol/clientCapabilities": {},
                } }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["id"], "discover-1");
        let result = &reply["result"];
        assert_eq!(result["resultType"], "complete", "{reply}");
        assert_eq!(result["ttlMs"], 0);
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(result["supportedVersions"][0], "2026-07-28");
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            NAME
        );
    }

    #[test]
    fn stateless_tools_use_the_version_on_each_request() {
        let rt = rt();
        let meta =
            json!({ PROTOCOL_VERSION_META: STATELESS_VERSION, CLIENT_CAPABILITIES_META: {} });
        let list = handle(
            request(json!(1), "tools/list", json!({ "_meta": meta })),
            &rt,
        )
        .unwrap();
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["ttlMs"], 0);
        assert_eq!(list["result"]["cacheScope"], "private");
        assert_eq!(list["result"]["tools"], tools());

        let call = handle(
            request(
                json!(2),
                "tools/call",
                json!({ "_meta": meta, "name": "send_files", "arguments": {} }),
            ),
            &rt,
        )
        .unwrap();
        assert_eq!(call["result"]["resultType"], "complete");
        assert_eq!(call["result"]["isError"], true);

        let unsupported = handle(
            request(
                json!(3),
                "tools/list",
                json!({ "_meta": { PROTOCOL_VERSION_META: "2099-01-01", CLIENT_CAPABILITIES_META: {} } }),
            ),
            &rt,
        )
        .unwrap();
        let error = &unsupported["error"];
        assert_eq!(error["code"], UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(error["data"]["requested"], "2099-01-01");
        assert_eq!(error["data"]["supported"], json!(supported_versions()));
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
        let resources = handle(request(json!("r1"), "resources/list", json!({})), &rt).unwrap();
        assert_eq!(resources["result"]["resources"], json!([]));
        let templates = handle(
            request(json!("r2"), "resources/templates/list", json!({})),
            &rt,
        )
        .unwrap();
        assert_eq!(templates["result"]["resourceTemplates"], json!([]));

        let reply = handle(request(json!("a"), "prompts/list", json!({})), &rt).unwrap();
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
                "wake_device",
                "pool_status",
                "pool_watch",
                "pool_run",
                "pool_submit",
                "pool_jobs",
                "pool_logs",
                "pool_wait",
                "pool_cancel",
                "pool_map",
                "pool_pipeline",
                "computer_use_start",
                "computer_use_step",
                "computer_use_stop",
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
                arguments[name] = match tool["inputSchema"]["properties"][name]["type"].as_str() {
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
    fn wake_device_requires_device_or_mac() {
        let reply = handle(
            request(
                json!(8),
                "tools/call",
                json!({ "name": "wake_device", "arguments": {} }),
            ),
            &rt(),
        )
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("supply either `device`"), "{text}");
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
        // Cargo names the library's own builds and test programs after the
        // crate, so a registration made from one is still Computer Link's.
        assert!(is_program(Path::new(
            r"C:\Users\u\target\release\deps\computer_link.exe"
        )));
        assert!(is_program(Path::new("deps/computer_link-22174c9226740879")));
        assert!(!is_program(Path::new("computer_linker.exe")));
        assert!(!is_program(Path::new("ord.exe")));
        assert!(!is_program(Path::new("/usr/bin/node")));
    }

    #[test]
    fn non_tool_methods_run_synchronously_without_a_tokio_runtime() {
        let init = handle_sync(&request(
            json!(1),
            "initialize",
            json!({ "protocolVersion": LEGACY_VERSIONS[0] }),
        ))
        .expect("initialize replies");
        assert_eq!(init["result"]["protocolVersion"], LEGACY_VERSIONS[0]);

        let listed = handle_sync(&request(json!(2), "tools/list", json!({}))).expect("list");
        assert!(!listed["result"]["tools"].as_array().unwrap().is_empty());

        let ping = handle_sync(&request(json!(3), "ping", json!({}))).expect("ping");
        assert_eq!(ping["result"], json!({}));

        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle_sync(&note).is_none());
    }

    #[test]
    fn get_and_send_files_accept_dest_alias_for_to() {
        let get: GetArgs = serde_json::from_value(json!({
            "device": "room-pc",
            "paths": ["a.txt"],
            "dest": "/tmp/out"
        }))
        .unwrap();
        assert_eq!(get.to.as_deref(), Some(Path::new("/tmp/out")));

        let send: SendArgs = serde_json::from_value(json!({
            "device": "room-pc",
            "paths": ["/tmp/a.txt"],
            "destination": "inbox"
        }))
        .unwrap();
        assert_eq!(send.to.as_deref(), Some("inbox"));
    }
}
