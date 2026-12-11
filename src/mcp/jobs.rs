//! MCP tools for work that outlasts a tool call (`crate::jobs`).

use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Reply;
use super::policy::Policy;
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
    #[serde(default)]
    confirm: bool,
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
    let policy = Policy::of(&args.device).await?;
    let policy = policy.as_ref();
    Policy::named_folder(policy, args.cwd.as_deref(), "cwd")?;
    if let Some(output) = &args.output {
        Policy::folder(policy, &joined(args.cwd.as_deref().unwrap_or("~"), output))?;
    }
    Policy::confirm_command(policy, &args.command, args.confirm)?;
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

/// `output` as the job sees it: a relative path starts at `cwd`.
fn joined(cwd: &str, output: &str) -> String {
    let drive = output.as_bytes().get(1) == Some(&b':');
    let whole = output == "~" || output.starts_with(['/', '\\']) || output.starts_with("~/");
    if whole || drive || output.starts_with("~\\") {
        output.to_owned()
    } else {
        format!("{cwd}/{output}")
    }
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PullArgs {
    id: String,
    to: Option<PathBuf>,
    #[serde(default)]
    delete: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    confirm: bool,
    via: Option<String>,
    #[serde(default = "super::default_port")]
    port: u16,
}

pub(super) async fn pull(args: PullArgs) -> Result<Reply> {
    ensure!(
        !args.delete || args.dry_run || args.confirm,
        "delete removes files on this computer. Call again with dry_run to see which, ask the \
         user, and then set confirm"
    );
    let job = jobs::load(&args.id)?;
    // The job's own folder is Computer Link's, so it's always allowed.
    if let (Some(folder), Some(output)) = (&job.folder, &job.output)
        && *output != format!("{folder}/out")
        && *output != format!("{folder}\\out")
    {
        let policy = Policy::of(&job.device).await?;
        Policy::folder(policy.as_ref(), output)?;
    }
    let pull = jobs::Pull {
        id: args.id,
        to: args.to,
        delete: args.delete,
        dry_run: args.dry_run,
        via: super::route(args.via.as_deref())?,
        port: super::check_port(args.port)?,
    };
    super::sync_reply(pull.run(false).await?)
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
                    "confirm": super::confirm_schema(),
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
            "name": "pull_job",
            "title": "Get a job's results",
            "description": "Copy a job's output folder to this computer, only what is new or \
                changed. One-way: nothing is copied back. The device must be hosting. With \
                `delete`, also needs `dry_run`, or `confirm` once the user has agreed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id_schema(),
                    "to": {
                        "type": "string",
                        "description": "Folder on this computer, created when missing. Use an \
                            absolute path. Defaults to a folder named after the job in this \
                            computer's received-files folder.",
                    },
                    "delete": {
                        "type": "boolean",
                        "description": "Also delete local files the output folder doesn't have.",
                    },
                    "dry_run": {
                        "type": "boolean",
                        "description": "Only list what would change.",
                    },
                    "confirm": super::confirm_schema(),
                    "via": super::via_schema(),
                    "port": super::port_schema(),
                },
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

#[cfg(test)]
mod tests {
    use super::joined;

    #[test]
    fn relative_output_starts_at_the_working_folder() {
        assert_eq!(joined("~/work", "out"), "~/work/out");
        for whole in ["~", "~/out", r"~\out", "/out", r"C:\out", r"\\pc\share"] {
            assert_eq!(joined("~/work", whole), whole);
        }
    }
}
