//! Phone panel computer status JSON (selected-device Probe + Load).

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use anyhow::{Result, anyhow};
use serde::Serialize;

use crate::proto::{HostDisplays, HostHardware, HostLoad};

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
    pub load: Option<HostLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HostHardwareView>,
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

pub(crate) fn status_offline() -> ComputerStatus {
    ComputerStatus {
        online: false,
        reachable: false,
        busy: false,
        os: None,
        commit: None,
        load: None,
        hardware: None,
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
        load: None,
        hardware: None,
        displays: None,
        reason: Some(reason),
    }
}

pub(crate) fn status_reachable(
    busy: bool,
    os: String,
    commit: Option<String>,
    load: Option<HostLoad>,
    hardware: Option<&HostHardware>,
    displays: HostDisplays,
) -> ComputerStatus {
    ComputerStatus {
        online: true,
        reachable: true,
        busy,
        os: Some(os),
        commit,
        load,
        hardware: hardware.map(HostHardwareView::from_host),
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
            Some(HostLoad {
                cpu_percent: Some(10),
                ..HostLoad::default()
            }),
            Some(&hardware),
            displays,
        );
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["busy"], true);
        assert_eq!(json["load"]["cpu_percent"], 10);
        assert_eq!(json["hardware"]["power_note"], "note");
        assert_eq!(json["displays"]["screens"][0]["name"], "HDMI-0");
        assert!(json.get("reason").is_none());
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
