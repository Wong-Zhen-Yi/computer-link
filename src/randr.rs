//! The X server's video outputs: one reader for everything that asks which
//! monitors there are, and one way to change them.
//!
//! Reading goes over the X connection, so it starts no process. Changes go
//! through the `xrandr` program, which works out the CRTCs and the size of the
//! desktop for itself.

use std::process::Command;

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _, ModeFlag};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

/// One video output, with or without a monitor on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    pub name: String,
    /// A monitor is plugged in, or the driver was told there is one.
    pub connected: bool,
    pub primary: bool,
    pub modes: Vec<Mode>,
    /// The monitor's own choice among `modes`.
    pub preferred: Option<usize>,
    /// Where the output is on the desktop, when it is on.
    pub area: Option<Area>,
    pub edid: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mode {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub hz: f64,
    pub interlaced: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    /// The size on the desktop, after any rotation.
    pub width: u32,
    pub height: u32,
    pub mode: Mode,
}

impl Output {
    pub fn on(&self) -> bool {
        self.area.is_some()
    }
}

/// The first x to the right of everything on the desktop.
pub fn right_edge(outputs: &[Output]) -> i32 {
    outputs
        .iter()
        .filter_map(|output| output.area.as_ref())
        .map(|area| area.x.saturating_add(area.width as i32))
        .max()
        .unwrap_or(0)
}

/// Every output on this X display. `probe` asks the driver to look for
/// monitors again, which is slow on some hardware; without it the server
/// answers from what it already knows.
pub fn read(probe: bool) -> Result<Vec<Output>> {
    let (conn, screen) = x11rb::connect(None).context("cannot open the X display")?;
    let root = conn.setup().roots[screen].root;
    let no_answer = "the X server did not answer about its monitors";
    let (outputs, modes, names, stamp) = if probe {
        let r = conn
            .randr_get_screen_resources(root)?
            .reply()
            .context(no_answer)?;
        (r.outputs, r.modes, r.names, r.config_timestamp)
    } else {
        let r = conn
            .randr_get_screen_resources_current(root)?
            .reply()
            .context(no_answer)?;
        (r.outputs, r.modes, r.names, r.config_timestamp)
    };
    let modes = named_modes(&modes, &names);
    let primary = conn
        .randr_get_output_primary(root)?
        .reply()
        .map(|reply| reply.output)
        .unwrap_or(0);
    let edid_atom = conn.intern_atom(false, b"EDID")?.reply()?.atom;

    let mut found = Vec::with_capacity(outputs.len());
    for id in outputs {
        let info = conn.randr_get_output_info(id, stamp)?.reply()?;
        let area = match info.crtc {
            0 => None,
            crtc => {
                let crtc = conn.randr_get_crtc_info(crtc, stamp)?.reply()?;
                (crtc.width > 0 && crtc.height > 0).then(|| Area {
                    x: i32::from(crtc.x),
                    y: i32::from(crtc.y),
                    width: u32::from(crtc.width),
                    height: u32::from(crtc.height),
                    mode: modes
                        .iter()
                        .find(|(id, _)| *id == crtc.mode)
                        .map(|(_, mode)| mode.clone())
                        .unwrap_or_default(),
                })
            }
        };
        let edid = conn
            .randr_get_output_property(id, edid_atom, AtomEnum::ANY, 0, 64, false, false)?
            .reply()
            .map(|reply| reply.data)
            .unwrap_or_default();
        found.push(Output {
            name: String::from_utf8_lossy(&info.name).trim().to_owned(),
            connected: info.connection == randr::Connection::CONNECTED,
            primary: id == primary,
            modes: info
                .modes
                .iter()
                .filter_map(|id| modes.iter().find(|(known, _)| known == id))
                .map(|(_, mode)| mode.clone())
                .collect(),
            preferred: (info.num_preferred > 0).then_some(0),
            area,
            edid,
        });
    }
    Ok(found)
}

/// Runs `xrandr` with `args`.
pub fn change(args: &[String]) -> Result<()> {
    let output = Command::new("xrandr")
        .args(args)
        .output()
        .context("the xrandr program is not installed")?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let out = String::from_utf8_lossy(&output.stdout);
    let detail = if err.trim().is_empty() { out } else { err };
    bail!("xrandr {} failed: {}", args.join(" "), detail.trim())
}

/// Pairs each mode with its name, which the server sends as one run of bytes.
fn named_modes(modes: &[randr::ModeInfo], names: &[u8]) -> Vec<(u32, Mode)> {
    let mut at = 0;
    modes
        .iter()
        .map(|mode| {
            let end = (at + usize::from(mode.name_len)).min(names.len());
            let name = String::from_utf8_lossy(&names[at..end]).into_owned();
            at = end;
            let flag = |flag: ModeFlag| u32::from(mode.mode_flags) & u32::from(flag) != 0;
            let interlaced = flag(ModeFlag::INTERLACE);
            (
                mode.id,
                Mode {
                    name,
                    width: u32::from(mode.width),
                    height: u32::from(mode.height),
                    hz: refresh(
                        mode.dot_clock,
                        mode.htotal,
                        mode.vtotal,
                        interlaced,
                        flag(ModeFlag::DOUBLE_SCAN),
                    ),
                    interlaced,
                },
            )
        })
        .collect()
}

fn refresh(dot_clock: u32, htotal: u16, vtotal: u16, interlaced: bool, doubled: bool) -> f64 {
    let pixels = f64::from(htotal) * f64::from(vtotal);
    if pixels <= 0.0 {
        return 0.0;
    }
    let hz = f64::from(dot_clock) / pixels;
    // An interlaced frame takes two sweeps; a doubled one draws each line twice.
    hz * if interlaced { 2.0 } else { 1.0 } / if doubled { 2.0 } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_counts_fields_and_doubled_lines() {
        assert!((refresh(148_500_000, 2200, 1125, false, false) - 60.0).abs() < 0.01);
        assert!((refresh(74_250_000, 2200, 1125, true, false) - 60.0).abs() < 0.01);
        assert!((refresh(148_500_000, 2200, 1125, false, true) - 30.0).abs() < 0.01);
        assert_eq!(refresh(148_500_000, 0, 1125, false, false), 0.0);
    }

    #[test]
    fn right_edge_ignores_outputs_that_are_off() {
        let on = |x, width| Output {
            area: Some(Area {
                x,
                width,
                ..Area::default()
            }),
            ..Output::default()
        };
        assert_eq!(
            right_edge(&[on(0, 1920), Output::default(), on(1920, 2560)]),
            4480
        );
        assert_eq!(right_edge(&[]), 0);
    }
}
