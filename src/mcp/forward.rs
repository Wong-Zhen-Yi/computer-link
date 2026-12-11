//! MCP `start_forward`, `list_forwards` and `stop_forward`. A forward lasts
//! until it is stopped or the agent disconnects.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::policy::Policy;
use super::{Reply, check_port, lock, ssh::Remote};
use crate::forward::Forward;

/// How long a forward has to open.
const OPEN: Duration = Duration::from_secs(20);
/// How long this program waits for forwards to close before it ends.
const CLOSE: Duration = Duration::from_secs(2);

struct Open {
    device: String,
    remote_port: u16,
    local_port: u16,
    /// Sending closes it.
    stop: mpsc::Sender<()>,
}

/// Forwards being opened or open. Each is held by a thread of its own.
static FORWARDS: Mutex<Vec<Open>> = Mutex::new(Vec::new());
/// Told whenever one leaves [`FORWARDS`].
static CLOSED: Condvar = Condvar::new();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartArgs {
    device: String,
    remote_port: u16,
    local_port: Option<u16>,
    user: Option<String>,
    port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StopArgs {
    local_port: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListArgs {}

pub(super) async fn start(args: StartArgs) -> Result<Reply> {
    let remote_port = check_port(args.remote_port)?;
    let local_port = check_port(args.local_port.unwrap_or(remote_port))?;
    let policy = Policy::of(&args.device).await?;
    // A server there can reach far more than a folder.
    Policy::anywhere(
        policy.as_ref(),
        "its ports can't be forwarded. Ask the user to run `cl forward`",
    )?;
    let remote = Remote::find(&args.device, args.user, args.port).await?;
    let (stop, stopped) = mpsc::channel(1);
    let (opened, open) = oneshot::channel();
    let name = remote.name.clone();
    // On Linux, ssh ends with the thread that started it, and the thread of
    // this call ends with its answer.
    std::thread::spawn(move || {
        hold(remote, remote_port, local_port, (stop, stopped), opened);
    });
    // Dropped when the agent cancels, which closes the forward.
    open.await
        .map_err(|_| anyhow!("the forward ended unexpectedly"))??;
    Reply::ok(serde_json::to_string_pretty(&json!({
        "device": name,
        "remote_port": remote_port,
        "local_address": format!("127.0.0.1:{local_port}"),
    }))?)
}

/// Opens a forward and keeps it open, saying on `opened` how opening went.
fn hold(
    remote: Remote,
    remote_port: u16,
    local_port: u16,
    (stop, mut stopped): (mpsc::Sender<()>, mpsc::Receiver<()>),
    mut opened: oneshot::Sender<Result<()>>,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = opened.send(Err(e.into()));
            return;
        }
    };
    let entry = Entry::new(Open {
        device: remote.name.clone(),
        remote_port,
        local_port,
        stop: stop.clone(),
    });
    runtime.block_on(async {
        let opening = async {
            let mut forward = Forward::start(&remote, remote_port, local_port, false).await?;
            forward.opened().await?;
            anyhow::Ok(forward)
        };
        let forward = tokio::select! {
            result = tokio::time::timeout(OPEN, opening) => {
                result
                    .context("the device did not answer in time")
                    .and_then(|result| result)
            }
            _ = stopped.recv() => return,
            () = opened.closed() => return,
        };
        let mut forward = match forward {
            Ok(forward) => forward,
            Err(e) => {
                // Off the list first, so the agent can try again at once.
                drop(entry);
                let _ = opened.send(Err(e));
                return;
            }
        };
        if opened.send(Ok(())).is_err() {
            return;
        }
        tokio::select! {
            _ = stopped.recv() => {}
            ended = forward.ended() => {
                ::log::warn!("the forward to {} ended: {ended:?}", forward.device);
            }
        }
        // ssh is gone before the list says so.
        drop(forward);
        drop(entry);
    });
}

/// A place in [`FORWARDS`], given up when this is dropped.
struct Entry(mpsc::Sender<()>);

impl Entry {
    fn new(open: Open) -> Self {
        let stop = open.stop.clone();
        lock(&FORWARDS).push(open);
        Self(stop)
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        lock(&FORWARDS).retain(|open| !open.stop.same_channel(&self.0));
        CLOSED.notify_all();
    }
}

pub(super) async fn list(ListArgs {}: ListArgs) -> Result<Reply> {
    let list: Vec<_> = lock(&FORWARDS)
        .iter()
        .map(|open| {
            json!({
                "device": open.device,
                "remote_port": open.remote_port,
                "local_address": format!("127.0.0.1:{}", open.local_port),
            })
        })
        .collect();
    Reply::ok(serde_json::to_string_pretty(&list)?)
}

pub(super) async fn stop(args: StopArgs) -> Result<Reply> {
    let stop = lock(&FORWARDS)
        .iter()
        .find(|open| open.local_port == args.local_port)
        .map(|open| open.stop.clone())
        .with_context(|| {
            format!(
                "nothing is forwarded from port {}; see list_forwards",
                args.local_port
            )
        })?;
    // A full queue or a closed one is already stopping.
    let _ = stop.try_send(());
    let _ = tokio::time::timeout(CLOSE, stop.closed()).await;
    Reply::ok(format!("127.0.0.1:{} is closed.", args.local_port))
}

/// Closes them all. Linux and Windows do it anyway when this program ends;
/// macOS doesn't.
pub(super) fn stop_all() {
    let open = lock(&FORWARDS);
    for forward in open.iter() {
        let _ = forward.stop.try_send(());
    }
    let _ = CLOSED.wait_timeout_while(open, CLOSE, |open| !open.is_empty());
}

pub(super) fn tools() -> Vec<Value> {
    let port = |description: &str| json!({ "type": "integer", "minimum": 1, "maximum": 65535, "description": description });
    vec![
        json!({
            "name": "start_forward",
            "title": "Forward a port",
            "description": "Make a server that listens on a device's 127.0.0.1 reachable on this \
                computer's 127.0.0.1, over SSH. Returns the local address. It lasts until \
                stop_forward, or until you disconnect. Needs the same SSH login as run_command.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": super::device_schema(),
                    "remote_port": port("The server's port on the device."),
                    "local_port": port("The port on this computer. Defaults to the same number."),
                    "user": {
                        "type": "string",
                        "description": "Optional SSH login, as in run_command.",
                    },
                    "port": port("Optional SSH port."),
                },
                "required": ["device", "remote_port"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true,
            },
        }),
        json!({
            "name": "list_forwards",
            "title": "List forwarded ports",
            "description": "List the ports start_forward has open in this session.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "stop_forward",
            "title": "Stop forwarding a port",
            "description": "Close a port that start_forward opened.",
            "inputSchema": {
                "type": "object",
                "properties": { "local_port": port("The port on this computer.") },
                "required": ["local_port"],
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            },
        }),
    ]
}
