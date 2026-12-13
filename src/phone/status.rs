//! Phone panel computer status JSON (selected-device Probe + Load).

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use anyhow::{Result, anyhow};
use serde::Serialize;

use crate::hardware;
use crate::proto::{
    HostActivity, HostActivityPrecision, HostDisplays, HostFanControl, HostFans, HostHardware,
    HostLoad,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StatusReason {
    Offline,
    Unreachable,
    Timeout,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ComputerStatus {
    pub online: bool,
    pub reachable: bool,
    pub busy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub our_commit: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub topology_capable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<HostLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HostHardwareView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<HardwareDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displays: Option<HostDisplays>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<StatusReason>,
}

/// Phone-facing hardware subset used by the panel tiles.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HostHardwareView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_watts: Option<f64>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub power_note: String,
}

impl HostHardwareView {
    pub fn from_host(h: &HostHardware) -> Self {
        Self {
            memory_used: h.memory_used,
            memory_total: h.memory_total,
            power_watts: h.power_watts,
            power_note: h.power_note.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct GpuView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub celsius: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DriveView {
    pub mount: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub disk: String,
    pub used: u64,
    pub total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub celsius: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FanView {
    pub label: String,
    pub rpm: u32,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProcessView {
    pub pid: u32,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_tenths: Option<u16>,
    pub memory: u64,
    pub own: bool,
}

/// Full hardware dashboard + Activity processes for `?detail=1`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HardwareDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_ghz: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_1: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_total: Option<u64>,
    pub gpus: Vec<GpuView>,
    pub drives: Vec<DriveView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_down: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_up: Option<f64>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub power_detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_cost_hour: Option<String>,
    pub fans: Vec<FanView>,
    pub fan_controls: Vec<HostFanControl>,
    pub processes: Vec<ProcessView>,
}

impl HardwareDetail {
    pub fn from_host(
        load: HostLoad,
        hardware: HostHardware,
        activity: HostActivity,
        fans: HostFans,
        activity_precision: HostActivityPrecision,
    ) -> Self {
        let snap =
            hardware::Snapshot::from_host(load, hardware, activity, fans, activity_precision);
        let processes = snap
            .processes
            .iter()
            .enumerate()
            .map(|(i, p)| ProcessView {
                pid: p.pid,
                name: p.name.clone(),
                cpu_percent: p.cpu_percent,
                cpu_tenths: snap.process_cpu_tenths(i),
                memory: p.memory,
                own: p.own,
            })
            .collect();
        Self {
            uptime_secs: snap.uptime_secs,
            uptime_label: snap.uptime_secs.map(hardware::format_uptime),
            cpu_ghz: snap.cpu_ghz,
            load_1: snap.load_1,
            swap_used: snap.swap_used,
            swap_total: snap.swap_total,
            gpus: snap
                .gpus
                .into_iter()
                .map(|g| GpuView {
                    name: g.name,
                    percent: g.percent,
                    celsius: g.celsius,
                    memory_used: g.memory_used,
                    memory_total: g.memory_total,
                    watts: g.watts,
                })
                .collect(),
            drives: snap
                .drives
                .into_iter()
                .map(|d| DriveView {
                    mount: d.mount,
                    disk: d.disk,
                    used: d.used,
                    total: d.total,
                    celsius: d.celsius,
                })
                .collect(),
            net_down: snap.net_down,
            net_up: snap.net_up,
            power_detail: snap.power_detail,
            power_cost_hour: snap.power_watts.map(hardware::format_cost_per_hour),
            fans: snap
                .fans
                .into_iter()
                .map(|f| FanView {
                    label: f.label,
                    rpm: f.rpm,
                })
                .collect(),
            fan_controls: snap.fan_controls,
            processes,
        }
    }
}

pub(crate) fn status_offline() -> ComputerStatus {
    ComputerStatus {
        online: false,
        reachable: false,
        busy: false,
        os: None,
        commit: None,
        our_commit: crate::update::commit().map(String::from),
        topology_capable: false,
        load: None,
        hardware: None,
        detail: None,
        displays: None,
        reason: Some(StatusReason::Offline),
    }
}

pub(crate) fn status_unreachable(online: bool, reason: StatusReason) -> ComputerStatus {
    ComputerStatus {
        online,
        reachable: false,
        busy: false,
        os: None,
        commit: None,
        our_commit: crate::update::commit().map(String::from),
        topology_capable: false,
        load: None,
        hardware: None,
        detail: None,
        displays: None,
        reason: Some(reason),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn status_reachable(
    busy: bool,
    os: String,
    commit: Option<String>,
    topology_capable: bool,
    load: Option<HostLoad>,
    hardware: Option<&HostHardware>,
    detail: Option<HardwareDetail>,
    displays: HostDisplays,
) -> ComputerStatus {
    ComputerStatus {
        online: true,
        reachable: true,
        busy,
        os: Some(os),
        commit,
        our_commit: crate::update::commit().map(String::from),
        topology_capable,
        load,
        hardware: hardware.map(HostHardwareView::from_host),
        detail,
        displays: Some(displays),
        reason: None,
    }
}

pub(crate) fn parse_status_query(query: Option<&str>) -> Result<(Ipv4Addr, NonZeroU16)> {
    let query = query.unwrap_or("");
    let mut address = None;
    let mut port = None;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        match key {
            "address" => address = Some(value.parse::<Ipv4Addr>()?),
            "port" => {
                let p: u16 = value.parse()?;
                port = Some(NonZeroU16::new(p).ok_or_else(|| anyhow!("port must be 1–65535"))?);
            }
            _ => {}
        }
    }
    let address = address.ok_or_else(|| anyhow!("missing address"))?;
    let port = port.ok_or_else(|| anyhow!("missing port"))?;
    Ok((address, port))
}

/// The screen asked for, if any: its index in `HostDisplays`.
pub(crate) fn parse_screen(query: Option<&str>) -> Option<u32> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("screen=")?.parse().ok())
}

/// Whether the caller asked for detailed hardware + process telemetry (`detail=1`).
pub(crate) fn parse_detail(query: Option<&str>) -> bool {
    query.is_some_and(|q| {
        q.split('&')
            .any(|pair| pair == "detail=1" || pair == "detail=true")
    })
}

/// Extracts and percent-decodes a query parameter value.
pub(crate) fn parse_query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        if parts.next() == Some(name) {
            return Some(url_decode(parts.next().unwrap_or("")));
        }
    }
    None
}

pub(crate) fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HostDisplay;

    #[test]
    fn offline_status_serializes_reason() {
        let json = serde_json::to_value(status_offline()).unwrap();
        assert_eq!(json["online"], false);
        assert_eq!(json["reachable"], false);
        assert_eq!(json["reason"], "offline");
        assert!(json.get("load").is_none());
        assert!(json.get("displays").is_none());
    }

    #[test]
    fn reachable_omits_reason_and_includes_load_and_displays() {
        let hardware = HostHardware {
            memory_total: Some(8),
            power_note: "note".into(),
            ..HostHardware::default()
        };
        let displays = HostDisplays {
            screens: vec![HostDisplay {
                index: 0,
                name: "HDMI-0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
            }],
            whole: true,
        };
        let status = status_reachable(
            true,
            "linux".into(),
            Some("abc".into()),
            true,
            Some(HostLoad {
                cpu_percent: Some(10),
                ..HostLoad::default()
            }),
            Some(&hardware),
            None,
            displays,
        );
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["busy"], true);
        assert_eq!(json["topology_capable"], true);
        assert_eq!(json["load"]["cpu_percent"], 10);
        assert_eq!(json["hardware"]["power_note"], "note");
        assert_eq!(json["displays"]["screens"][0]["name"], "HDMI-0");
        assert!(json.get("reason").is_none());
    }

    #[test]
    fn parse_detail_and_query_param_work() {
        assert!(parse_detail(Some("address=100.64.0.1&detail=1")));
        assert!(parse_detail(Some("detail=true")));
        assert!(!parse_detail(Some("address=100.64.0.1")));
        assert_eq!(
            parse_query_param(Some("path=%2Fhome%2Fuser%2Fmy+files&port=47820"), "path").as_deref(),
            Some("/home/user/my files")
        );
    }

    #[test]
    fn parse_screen_reads_an_optional_index() {
        assert_eq!(parse_screen(Some("address=100.64.0.1&screen=2")), Some(2));
        assert_eq!(parse_screen(Some("address=100.64.0.1")), None);
        assert_eq!(parse_screen(Some("screen=x")), None);
        assert_eq!(parse_screen(None), None);
    }

    #[test]
    fn parse_status_query_requires_address_and_port() {
        let (ip, port) = parse_status_query(Some("address=100.64.0.1&port=47820")).unwrap();
        assert_eq!(ip, "100.64.0.1".parse::<Ipv4Addr>().unwrap());
        assert_eq!(port.get(), 47820);
        assert!(parse_status_query(Some("address=100.64.0.1")).is_err());
        assert!(parse_status_query(Some("port=47820")).is_err());
        assert!(parse_status_query(Some("address=100.64.0.1&port=0")).is_err());
    }
}
