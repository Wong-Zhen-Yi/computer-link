//! MCP tools for work that outlasts a tool call (`crate::jobs`).

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Reply;
use crate::jobs;

const DEFAULT_LINES: u32 = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartArgs {
    device: String,
    command: String,
    cwd: Option<String>,
    output: Option<String>,
    user: Option<String>,
    port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IdArgs {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LogsArgs {
    id: String,
    tail: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListArgs {}

pub(super) async fn start(args: StartArgs) -> Result<Reply> {
    let start = jobs::Start {
        device: args.device,
        command: args.command,
        cwd: args.cwd,
        output: args.output,
        user: args.user,
        port: args.port,
    };
    answer(&start.run(false).await?)
}

pub(super) async fn status(args: IdArgs) -> Result<Reply> {
    answer(&jobs::status(&args.id, false).await?)
}

pub(super) async fn stop(args: IdArgs) -> Result<Reply> {
    answer(&jobs::stop(&args.id, false).await?)
}

pub(super) async fn list(ListArgs {}: ListArgs) -> Result<Reply> {
    Reply::ok(serde_json::to_string_pretty(&jobs::list()?)?)
}

pub(super) async fn logs(args: LogsArgs) -> Result<Reply> {
    let tail = args.tail.unwrap_or(DEFAULT_LINES);
    ensure!(tail > 0, "tail must be at least 1");
    let output = jobs::logs(&args.id, Some(tail), false, false).await?;
    Reply::ok(serde_json::to_string_pretty(&json!({
        "id": args.id,
        "log": output.stdout,
        "truncated": output.truncated,
    }))?)
}

fn answer(job: &jobs::Job) -> Result<Reply> {
    Reply::ok(serde_json::to_string_pretty(job)?)
}

fn id_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "Job ID from start_job or list_jobs.",
    })
}

pub(super) fn tools() -> Vec<Value> {
    let reads = json!({ "readOnlyHint": true, "openWorldHint": false });
    vec![
        json!({
            "name": "start_job",
            "title": "Start a job",
            "description": "Start a command on one of your devices that may take longer than a \
                tool call, over SSH, and return at once with a job `id`. It keeps running when \
                this computer disconnects. Write results to the folder in the environment \
                variable CL_JOB_OUT. Follow it with job_status and job_logs. \
                The command is Windows PowerShell on Windows and the account's own shell \
                elsewhere. Needs the same SSH login as run_command.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": super::device_schema(),
                    "command": { "type": "string", "minLength": 1 },
                    "cwd": {
                        "type": "string",
                        "description": "Folder on the device to run in. `~` and relative paths \
                            start at its home folder, which is the default.",
                    },
                    "output": {
                        "type": "string",
                        "description": "Folder on the device for results, instead of the job's \
                            own. Relative paths start at `cwd`. Created when missing.",
                    },
                    "user": {
                        "type": "string",
                        "description": "Optional SSH login, as in run_command.",
                    },
                    "port": {
                        "type": "integer", "minimum": 1, "maximum": 65535,
                        "description": "Optional SSH port.",
                    },
                },
                "required": ["device", "command"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        }),
        json!({
            "name": "job_status",
            "title": "Check a job",
            "description": "Say whether a job is running, finished (with exit_code and ended_at), \
                stopped, or lost (the device restarted, or something else ended it). Times are \
                Unix seconds.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id_schema() },
                "required": ["id"],
            },
            "annotations": reads.clone(),
        }),
        json!({
            "name": "job_logs",
            "title": "Read a job's output",
            "description": "Return the last lines a job has printed, both standard output and \
                errors. At most 32 KiB: the start and the end are kept.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id_schema(),
                    "tail": { "type": "integer", "minimum": 1, "default": DEFAULT_LINES,
                              "description": "How many lines." },
                },
                "required": ["id"],
            },
            "annotations": reads.clone(),
        }),
        json!({
            "name": "stop_job",
            "title": "Stop a job",
            "description": "End a running job and the processes it started.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id_schema() },
                "required": ["id"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": true,
                "openWorldHint": false,
            },
        }),
        json!({
            "name": "list_jobs",
            "title": "List jobs",
            "description": "List the jobs started from this computer, newest first, as last \
                heard of. job_status asks the device.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": reads,
        }),
    ]
}
