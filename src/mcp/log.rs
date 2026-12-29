//! The log of everything agents ask `cl mcp` to do, and `cl mcp log`, which
//! prints it.
//!
//! Every `cl mcp` process appends to `mcp-commands.jsonl` in the data
//! directory: a `request` line before a message is acted on, so a call that
//! never finishes still shows up, and a `result` line once it is answered.
//! Arguments are kept, because they are what was asked for. Command output
//! and other answers are not, only whether the call worked.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::proto::{AgentActivity, AgentCall, AgentOutcome, AgentSession};
use crate::tailscale_log::{one_line, utc};

const FILE: &str = "mcp-commands.jsonl";
/// Past this size the log moves to `mcp-commands.1.jsonl` and starts over.
const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Parameters longer than this, as JSON, are cut.
const MAX_PARAMS: usize = 16 * 1024;
/// How much of the end of the log [`activity`] reads.
const ACTIVITY_TAIL: usize = 1024 * 1024;
/// How many calls [`activity`] reports. With [`ACTIVITY_ARGUMENTS`], this
/// keeps the reply well inside one protocol message.
const ACTIVITY_CALLS: usize = 60;
/// Arguments longer than this, as JSON, are cut in [`activity`].
const ACTIVITY_ARGUMENTS: usize = 600;
/// Strings in the arguments are cut to this, and lists to [`ACTIVITY_ITEMS`].
const ACTIVITY_STRING: usize = 160;
const ACTIVITY_ITEMS: usize = 8;

const CLIENT_INFO_META: &str = "io.modelcontextprotocol/clientInfo";

/// A logged request that has not been answered yet.
pub(super) struct Pending {
    call: String,
    started: Instant,
}

/// Logs a message from the agent. Responses, which ask for nothing, are not
/// logged. A log that can't be written never stops the request.
pub(super) fn request(message: &Value, legacy_client: &mut Option<String>) -> Option<Pending> {
    let method = message.get("method")?.as_str()?;
    let params = message.get("params").unwrap_or(&Value::Null);
    let meta = &params["_meta"];
    let client = if method == "server/discover" || meta.get(super::PROTOCOL_VERSION_META).is_some()
    {
        client_name(&meta[CLIENT_INFO_META])
    } else {
        if method == "initialize" {
            *legacy_client = client_name(&params["clientInfo"]);
        }
        legacy_client.clone()
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let now = now();
    let pending = Pending {
        // The time keeps calls apart when a process ID is used again.
        call: format!(
            "{}-{}-{}",
            std::process::id(),
            now.as_millis(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ),
        started: Instant::now(),
    };
    let record = request_record(&pending.call, now, client.as_deref(), message);
    write(&record);
    // A notification is not answered, so its line is the whole story.
    message.get("id").is_some().then_some(pending)
}

fn client_name(info: &Value) -> Option<String> {
    let name = info["name"].as_str()?;
    let version = info["version"].as_str().unwrap_or_default();
    Some(format!("{name} {version}").trim().to_owned())
}

/// Logs a line that was not JSON.
pub(super) fn invalid(error: &str) {
    let now = now();
    write(&json!({
        "event": "invalid",
        "utc": utc(now),
        "t_ms": now.as_millis() as u64,
        "pid": std::process::id(),
        "error": one_line(error),
    }));
}

impl Pending {
    /// Logs how the request ended.
    pub(super) fn answered(self, reply: &Value) {
        write(&result_record(&self.call, self.started.elapsed(), reply));
    }

    /// Logs that the agent gave up on the request.
    pub(super) fn cancelled(self) {
        let reply = json!({ "error": { "message": "cancelled" } });
        self.answered(&reply);
    }
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn request_record(call: &str, now: Duration, client: Option<&str>, message: &Value) -> Value {
    let method = &message["method"];
    let params = &message["params"];
    let mut record = json!({
        "event": "request",
        "call": call,
        "utc": utc(now),
        "t_ms": now.as_millis() as u64,
        "pid": std::process::id(),
        "method": method,
    });
    if let Some(client) = client {
        record["client"] = client.into();
    }
    if method == "tools/call" {
        record["tool"] = params["name"].clone();
        let mut args = crate::computer_use::loggable(&params["name"], &params["arguments"]);
        if params["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("cl_"))
            && let Some(fields) = args.as_object_mut()
        {
            fields.remove("stdin");
        }
        record["arguments"] = capped(&args);
    } else if !params.is_null() {
        record["params"] = capped(params);
    }
    record
}

/// `params`, or the start of its JSON when it is very long.
fn capped(params: &Value) -> Value {
    let mut text = params.to_string();
    if text.len() <= MAX_PARAMS {
        return params.clone();
    }
    text.truncate(text.floor_char_boundary(MAX_PARAMS));
    text.push('…');
    text.into()
}

fn result_record(call: &str, took: Duration, reply: &Value) -> Value {
    let now = now();
    let mut record = json!({
        "event": "result",
        "call": call,
        "utc": utc(now),
        "t_ms": now.as_millis() as u64,
        "pid": std::process::id(),
        "ms": took.as_millis() as u64,
        "ok": true,
    });
    if let Some(error) = reply["error"]["message"].as_str() {
        record["ok"] = false.into();
        record["error"] = one_line(error).into();
    } else if reply["result"]["isError"] == true {
        record["ok"] = false.into();
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        // A failed remote command answers with its output, which stays out
        // of the log.
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(fields)) if fields.contains_key("exit_code") => {
                record["exit_code"] = fields["exit_code"].clone();
                if let Some(hint) = fields.get("hint").and_then(Value::as_str) {
                    record["error"] = one_line(hint).into();
                }
            }
            _ => record["error"] = one_line(text).into(),
        }
    }
    record
}

fn path() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join(FILE))
}

fn write(record: &Value) {
    if let Err(e) = path().and_then(|path| append(&path, record)) {
        ::log::warn!("could not log an MCP command: {e:#}");
    }
}

/// Appends one line. Each agent session is its own process, so a lock file
/// keeps two of them from rotating the log at once and losing it.
fn append(path: &Path, record: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut lock_options = OpenOptions::new();
    lock_options.read(true).write(true).create(true);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Commands can hold secrets.
        lock_options.mode(0o600);
        options.mode(0o600);
    }
    let lock = lock_options.open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    if fs::metadata(path).is_ok_and(|m| m.len() + line.len() as u64 > MAX_BYTES) {
        fs::rename(path, path.with_extension("1.jsonl"))?;
    }
    options.open(path)?.write_all(&line)?;
    let _ = crate::settings::ensure_private_file(path);
    Ok(())
}

/// `cl mcp log`: prints the newest `count` commands, oldest first.
pub(super) fn show(count: usize, all: bool, as_json: bool) -> Result<()> {
    let path = path()?;
    let text = read(&path)?;
    let commands = commands(&text, all);
    if commands.is_empty() {
        eprintln!("No MCP commands logged yet in {}", path.display());
    }
    let mut out = std::io::stdout().lock();
    for (request, result) in &commands[commands.len().saturating_sub(count)..] {
        let line = if as_json {
            let mut whole = request.clone();
            whole["result"] = result.clone().unwrap_or(Value::Null);
            whole.to_string()
        } else {
            describe(request, result.as_ref())
        };
        match writeln!(out, "{line}") {
            // The reader, such as `head`, has seen enough.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
            written => written?,
        }
    }
    Ok(())
}

/// The whole log, the older file first.
fn read(path: &Path) -> Result<String> {
    let mut text = String::new();
    for file in [path.with_extension("1.jsonl"), path.to_owned()] {
        match fs::read(&file) {
            Ok(bytes) => text.push_str(&String::from_utf8_lossy(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("could not read {}", file.display()));
            }
        }
    }
    Ok(text)
}

/// Reads at most the last `max_bytes` across the rotated and current log files,
/// seeking directly to the tail instead of reading the entire files into memory.
fn read_tail(path: &Path, max_bytes: usize) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};

    fn tail_bytes(file: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        let mut f = match fs::File::open(file) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("could not read {}", file.display()));
            }
        };
        let len = f.metadata()?.len();
        let take = (len as usize).min(limit);
        let truncated = len > take as u64;
        if truncated {
            f.seek(SeekFrom::End(-(take as i64)))?;
        }
        let mut buf = Vec::with_capacity(take);
        f.read_to_end(&mut buf)?;
        if truncated {
            if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                buf.drain(..=nl);
            } else {
                buf.clear();
            }
        }
        Ok(Some(buf))
    }

    let current = tail_bytes(path, max_bytes)?.unwrap_or_default();
    if current.len() >= max_bytes {
        return Ok(String::from_utf8_lossy(&current).into_owned());
    }
    let remaining = max_bytes - current.len();
    let older = tail_bytes(&path.with_extension("1.jsonl"), remaining)?.unwrap_or_default();
    let mut out = String::with_capacity(older.len() + current.len());
    out.push_str(&String::from_utf8_lossy(&older));
    out.push_str(&String::from_utf8_lossy(&current));
    Ok(out)
}

/// The agents running `cl mcp` on this computer and their newest calls, for
/// the launcher's Agents screen here and on other computers.
pub(super) fn activity() -> AgentActivity {
    let text = match path().and_then(|path| read_tail(&path, ACTIVITY_TAIL)) {
        Ok(text) => text,
        Err(e) => {
            ::log::warn!("could not read the MCP log: {e:#}");
            return AgentActivity::default();
        }
    };
    activity_from(&text, &crate::activity::is_computer_link)
}

/// See [`activity`]. `alive` says whether a `cl mcp` process is still running.
fn activity_from(text: &str, alive: &dyn Fn(u32) -> bool) -> AgentActivity {
    let mut running = HashMap::new();
    let mut alive = |pid: u32| *running.entry(pid).or_insert_with(|| alive(pid));
    // Every request line names its process, so a long session whose
    // `initialize` has scrolled out of the tail is still found.
    let mut sessions: HashMap<u32, AgentSession> = HashMap::new();
    let mut requests = Vec::new();
    let mut results = HashMap::new();
    for record in text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        match record["event"].as_str() {
            Some("request") => {
                if let (Some(pid), Some(at)) = (record["pid"].as_u64(), record["t_ms"].as_u64()) {
                    let session = sessions.entry(pid as u32).or_insert_with(|| AgentSession {
                        client: String::new(),
                        pid: pid as u32,
                        started_ms: at,
                    });
                    if record["method"] == "initialize" {
                        // A pid used again by a later agent starts over.
                        session.started_ms = at;
                    }
                    if let Some(client) = record["client"].as_str() {
                        session.client = clean(client);
                    }
                }
                if record["method"] == "tools/call" {
                    requests.push(record);
                }
            }
            Some("result") => {
                if let Some(call) = record["call"].as_str() {
                    results.insert(call.to_owned(), record);
                }
            }
            _ => {}
        }
    }
    let mut sessions: Vec<_> = sessions
        .into_values()
        .filter(|session| alive(session.pid))
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.started_ms));

    let calls = requests
        .into_iter()
        .rev()
        .take(ACTIVITY_CALLS)
        .map(|request| {
            let result = request["call"]
                .as_str()
                .and_then(|call| results.remove(call));
            let ms = |result: &Value| result["ms"].as_u64().unwrap_or_default();
            let outcome = match &result {
                Some(result) if result["ok"] == true => AgentOutcome::Done { ms: ms(result) },
                Some(result) => AgentOutcome::Failed {
                    ms: ms(result),
                    exit_code: result["exit_code"].as_i64(),
                    error: clean(result["error"].as_str().unwrap_or_default()),
                },
                None if request["pid"].as_u64().is_some_and(|pid| alive(pid as u32)) => {
                    AgentOutcome::Running
                }
                None => AgentOutcome::NoAnswer,
            };
            let arguments = &request["arguments"];
            AgentCall {
                at_ms: request["t_ms"].as_u64().unwrap_or_default(),
                client: clean(request["client"].as_str().unwrap_or_default()),
                tool: clean(request["tool"].as_str().unwrap_or("?")),
                device: clean(arguments["device"].as_str().unwrap_or_default()),
                arguments: match arguments {
                    Value::Null => String::new(),
                    // Already cut by `capped`, so no longer JSON.
                    Value::String(text) => cut(&clean(text), ACTIVITY_ARGUMENTS),
                    other => cut(&shorten(other).to_string(), ACTIVITY_ARGUMENTS),
                },
                outcome,
            }
        })
        .collect();
    AgentActivity { sessions, calls }
}

/// `text` with control characters, which agents may send, made visible.
fn clean(text: &str) -> String {
    text.replace(char::is_control, "\u{fffd}")
}

/// The start of `text` when it is longer than `most` bytes.
fn cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(most)])
}

/// `value` with long strings and lists cut, so it stays JSON the launcher
/// can read when it is short enough.
fn shorten(value: &Value) -> Value {
    match value {
        Value::String(text) => cut(&clean(text), ACTIVITY_STRING).into(),
        Value::Array(items) => items.iter().take(ACTIVITY_ITEMS).map(shorten).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (clean(name), shorten(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// The requests in a log, oldest first, each with its result if it has one.
/// Only tool calls, unless `all`.
fn commands(text: &str, all: bool) -> Vec<(Value, Option<Value>)> {
    let mut requests = Vec::new();
    let mut results = HashMap::new();
    for record in text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        match (record["event"].as_str(), record["call"].as_str()) {
            (Some("result"), Some(call)) => {
                results.insert(call.to_owned(), record);
            }
            (Some("request"), _) if all || record["method"] == "tools/call" => {
                requests.push(record);
            }
            (Some("invalid"), _) if all => requests.push(record),
            _ => {}
        }
    }
    requests
        .into_iter()
        .map(|request| {
            let result = request["call"]
                .as_str()
                .and_then(|call| results.remove(call));
            (request, result)
        })
        .collect()
}

fn describe(request: &Value, result: Option<&Value>) -> String {
    let field = |name: &str| request[name].as_str().unwrap_or("?");
    let mut line = field("utc").to_owned();
    if let Some(client) = request["client"].as_str() {
        line += &format!("  {client}");
    }
    if request["event"] == "invalid" {
        line += &format!("  invalid JSON: {}", field("error"));
    } else if request["method"] == "tools/call" {
        line += &format!("  {}  {}", field("tool"), request["arguments"]);
    } else {
        line += &format!("  {}", field("method"));
    }
    match result {
        Some(result) => {
            line += if result["ok"] == true {
                "  ok"
            } else {
                "  FAILED"
            };
            line += &format!(" in {} ms", result["ms"]);
            if let Some(exit_code) = result.get("exit_code").filter(|code| !code.is_null()) {
                line += &format!(", exit code {exit_code}");
            }
            if let Some(error) = result["error"].as_str() {
                line += &format!(": {error}");
            }
        }
        None if request["method"] == "tools/call" => line += "  no answer",
        None => {}
    }
    // Agents choose these strings, so none may reach the terminal as controls.
    line.replace(char::is_control, "\u{fffd}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": arguments } })
    }

    fn tool_reply(text: &str, failed: bool) -> Value {
        json!({ "result": { "content": [{ "type": "text", "text": text }], "isError": failed } })
    }

    #[test]
    fn requests_keep_the_tool_and_its_arguments() {
        let message = call("run_command", json!({ "device": "pc", "command": "ls" }));
        let record = request_record("1", Duration::ZERO, Some("codex 1"), &message);
        assert_eq!(record["tool"], "run_command");
        assert_eq!(record["arguments"]["command"], "ls");
        assert_eq!(record["client"], "codex 1");

        let long = call("run_command", json!({ "command": "é".repeat(MAX_PARAMS) }));
        let record = request_record("1", Duration::ZERO, None, &long);
        assert!(record["arguments"].as_str().unwrap().len() <= MAX_PARAMS + 3);
    }

    #[test]
    fn results_leave_out_command_output() {
        let done = |reply| result_record("1", Duration::from_millis(5), &reply);

        let ok = done(tool_reply("{\"stdout\": \"hunter2\"}", false));
        assert_eq!(ok["ok"], true);
        assert!(!ok.to_string().contains("hunter2"));

        let exited = done(tool_reply(
            "{\"exit_code\": 3, \"stdout\": \"hunter2\"}",
            true,
        ));
        assert_eq!(
            (&exited["ok"], &exited["exit_code"]),
            (&json!(false), &json!(3))
        );
        assert!(!exited.to_string().contains("hunter2"));

        let hinted = done(tool_reply(
            "{\"exit_code\": null, \"hint\": \"timed out\"}",
            true,
        ));
        assert_eq!(hinted["error"], "timed out");

        assert_eq!(done(tool_reply("no\nhost", true))["error"], "no host");
        let refused = done(super::super::failure(json!(1), -32601, "unknown method"));
        assert_eq!(
            (&refused["ok"], &refused["error"]),
            (&json!(false), &json!("unknown method"))
        );
    }

    #[test]
    fn the_log_is_private_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        append(&path, &json!({ "n": 1 })).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        append(&path, &json!({ "n": 2 })).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"n\":2}\n");
        let old = fs::metadata(path.with_extension("1.jsonl")).unwrap();
        assert_eq!(old.len(), MAX_BYTES);
    }

    #[test]
    fn activity_lists_live_agents_and_newest_calls_first() {
        let at = |ms: u64| Duration::from_millis(ms);
        let init = json!({ "id": 0, "method": "initialize",
            "params": { "clientInfo": { "name": "codex", "version": "1" } } });
        let mut lines = vec![
            request_record("a", at(1), Some("codex 1"), &init),
            request_record(
                "b",
                at(2),
                Some("codex 1"),
                &call(
                    "run_command",
                    json!({ "device": "room-pc", "command": "ls" }),
                ),
            ),
            result_record("b", at(3), &tool_reply("{\"exit_code\": 2}", true)),
            request_record(
                "c",
                at(4),
                Some("codex 1"),
                &call(
                    "send_files",
                    json!({ "device": "rbn", "paths": ["x".repeat(900)] }),
                ),
            ),
            request_record(
                "d",
                at(5),
                Some("codex 1"),
                &call("list_devices", json!({})),
            ),
            result_record("d", at(6), &tool_reply("[]", false)),
        ];
        // A call from a process that has since ended.
        let mut gone = request_record(
            "e",
            at(7),
            Some("claude 2"),
            &call("list_devices", json!({})),
        );
        gone["pid"] = 1.into();
        lines.push(gone);
        let text = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let me = std::process::id();
        let activity = activity_from(&text, &|pid| pid == me);

        assert_eq!(activity.sessions.len(), 1);
        assert_eq!(activity.sessions[0].client, "codex 1");
        assert_eq!(activity.sessions[0].started_ms, 1);
        let tools: Vec<_> = activity.calls.iter().map(|c| c.tool.as_str()).collect();
        assert_eq!(
            tools,
            ["list_devices", "list_devices", "send_files", "run_command"]
        );
        assert_eq!(activity.calls[0].outcome, AgentOutcome::NoAnswer);
        assert!(matches!(
            activity.calls[1].outcome,
            AgentOutcome::Done { .. }
        ));
        assert_eq!(activity.calls[2].outcome, AgentOutcome::Running);
        assert_eq!(activity.calls[2].device, "rbn");
        assert!(activity.calls[2].arguments.len() <= ACTIVITY_ARGUMENTS + 3);
        let shortened: Value = serde_json::from_str(&activity.calls[2].arguments).unwrap();
        assert!(shortened["paths"][0].as_str().unwrap().ends_with('…'));
        assert!(matches!(
            activity.calls[3].outcome,
            AgentOutcome::Failed {
                exit_code: Some(2),
                ..
            }
        ));
        assert_eq!(activity.calls[3].device, "room-pc");

        let mut longest = activity.calls[2].clone();
        longest.arguments = "é".repeat(ACTIVITY_ARGUMENTS / 2 + 2);
        longest.outcome = AgentOutcome::Failed {
            ms: 1,
            exit_code: Some(1),
            error: "x".repeat(303),
        };
        let most = AgentActivity {
            sessions: activity.sessions.clone(),
            calls: vec![longest; ACTIVITY_CALLS],
        };
        let bytes = postcard::to_stdvec(&crate::proto::Reply::AgentActivity(most)).unwrap();
        assert!(bytes.len() < crate::proto::MAX_MESSAGE, "{}", bytes.len());
    }

    #[test]
    fn calls_are_paired_with_their_results() {
        let at = Duration::ZERO;
        let ping = json!({ "id": 1, "method": "ping" });
        let text = [
            request_record("a", at, None, &ping),
            request_record(
                "b",
                at,
                None,
                &call("send_files", json!({ "to": "\u{9b}31m" })),
            ),
            request_record("c", at, None, &call("list_devices", Value::Null)),
            result_record("c", at, &tool_reply("offline", true)),
        ]
        .map(|r| r.to_string())
        .join("\n");
        assert_eq!(commands(&text, true).len(), 3);
        let lines: Vec<_> = commands(&text, false)
            .iter()
            .map(|(request, result)| describe(request, result.as_ref()))
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("send_files") && lines[0].ends_with("no answer"));
        assert!(!lines[0].contains('\u{9b}'));
        assert!(
            lines[1].ends_with("FAILED in 0 ms: offline"),
            "{}",
            lines[1]
        );
    }
}
