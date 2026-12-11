//! MCP `power_device`: sleep, restart, shut down or wake a device.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::policy::{Action, Policy};
use super::{Reply, check_port, default_port, ssh};
use crate::proto::Power;
use crate::settings::WakeTargets;
use crate::{power, tailnet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    device: String,
    action: Wanted,
    #[serde(default)]
    confirm: bool,
    #[serde(default = "default_port")]
    port: u16,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Wanted {
    Sleep,
    Restart,
    Shutdown,
    Wake,
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    let port = check_port(args.port)?;
    // A broken policy stops this too, though it can't allow more than the
    // confirmation below does.
    Policy::of(&args.device).await?;
    let (action, power) = match args.action {
        Wanted::Wake => return wake(&args.device).await,
        Wanted::Sleep => (Action::Sleep, Power::Sleep),
        Wanted::Restart => (Action::Restart, Power::Restart),
        Wanted::Shutdown => (Action::Shutdown, Power::Shutdown),
    };
    // Always, whatever the policy: whoever is using it loses their work.
    ensure!(
        args.confirm,
        "{} ends what is running on {} and can lose unsaved work. Ask the user, and only if they \
         agree call again with `confirm`",
        action.name(),
        args.device
    );
    let status = tailnet::status().await?;
    let (ip, _) = ssh::find(&status, &args.device)?;
    Reply::ok(power::request(Some(&ip.to_string()), port, power).await?)
}

async fn wake(device: &str) -> Result<Reply> {
    let status = tailnet::status().await?;
    let (_, node) = ssh::find(&status, device)?;
    let targets = WakeTargets::read();
    let target = targets.get(node).with_context(|| {
        format!(
            "Wake-on-LAN isn't set up for {0}. Ask the user to enter its MAC address in Computer \
             Link, under Power… for {0}",
            node.short_name()
        )
    })?;
    let (relay, port) = match &target.relay {
        Some((relay, port)) => (Some(relay.as_str()), *port),
        None => (None, default_port()),
    };
    Reply::ok(power::request(relay, port, Power::Wake { mac: target.mac }).await?)
}

pub(super) fn tool() -> Value {
    json!({
        "name": "power_device",
        "title": "Sleep, restart, shut down or wake a device",
        "description": "Sleep, restart or shut down a hosting device, or wake one with \
            Wake-on-LAN. Everything but `wake` ends what is running there and always needs \
            `confirm`, after the user agreed. `wake` needs the device's MAC address saved in \
            Computer Link's Power dialog (capabilities.can_wake in list_devices). A reply means \
            the request was accepted: check list_devices for the result.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "device": super::device_schema(),
                "action": {
                    "type": "string",
                    "enum": ["sleep", "restart", "shutdown", "wake"],
                },
                "confirm": super::confirm_schema(),
                "port": super::port_schema(),
            },
            "required": ["device", "action"],
        },
        "annotations": {
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": false,
        },
    })
}
