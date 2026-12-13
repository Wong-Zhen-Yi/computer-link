//! Pure-Rust motherboard Super I/O fan sensor reader and PWM controller.
//!
//! Talks directly to desktop motherboard Super I/O chips over x86 I/O ports
//! (`0x2E`/`0x2F` and `0x4E`/`0x4F`) without any third-party monitoring apps:
//!
//! - **Nuvoton NCT6775 / NCT6776 / NCT6779 / NCT6791D–NCT6799D**
//! - **Nuvoton NCT6683D / NCT6687D** (e.g. MSI AM4/AM5 boards)
//! - **ITE IT86xx / IT87xx** (e.g. Gigabyte, ASUS, ASRock boards)
//!
//! On Linux, kernel `hwmon` drivers (`/sys/class/hwmon`) are always preferred
//! when loaded so we never race with the kernel. This module serves as a
//! direct fallback when no kernel Super I/O driver is loaded and `/dev/port`
//! is accessible, and is structured around [`PortIo`] so every chip protocol
//! is unit-tested in-memory.

use anyhow::{Result, bail};

use crate::proto::{FanMode, FanTarget, HostFanControl};

/// Low-level x86 I/O port access seam (implemented by `/dev/port` on Linux
/// and by an in-memory mock in tests).
pub(crate) trait PortIo {
    fn inb(&mut self, port: u16) -> Result<u8>;
    fn outb(&mut self, port: u16, value: u8) -> Result<()>;
}

const SIO_PORTS: [(u16, u16); 2] = [(0x2E, 0x2F), (0x4E, 0x4F)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChipFamily {
    NuvotonNct67xx,
    NuvotonNct668x,
    IteIt87xx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DetectedChip {
    pub(crate) family: ChipFamily,
    pub(crate) name: &'static str,
    pub(crate) chip_id: u16,
    pub(crate) base_addr: u16,
}

/// Probes both standard Super I/O config ports (`0x2E` and `0x4E`) for a
/// supported Nuvoton or ITE hardware monitor chip.
pub(crate) fn detect<P: PortIo>(io: &mut P) -> Option<DetectedChip> {
    for (addr, data) in SIO_PORTS {
        if let Some(chip) = probe_nuvoton(io, addr, data) {
            return Some(chip);
        }
        if let Some(chip) = probe_ite(io, addr, data) {
            return Some(chip);
        }
    }
    None
}

/// Lists CPU and case fans from the detected Super I/O chip.
pub(crate) fn list_fans<P: PortIo>(io: &mut P) -> Vec<HostFanControl> {
    let Some(chip) = detect(io) else {
        return Vec::new();
    };
    match chip.family {
        ChipFamily::NuvotonNct67xx => read_nct67xx_fans(io, chip),
        ChipFamily::NuvotonNct668x => read_nct668x_fans(io, chip),
        ChipFamily::IteIt87xx => read_ite_fans(io, chip),
    }
}

/// Sets a Super I/O fan channel (`sio:<chip>:<channel>`) to Auto, Full, or
/// manual PWM percentage.
pub(crate) fn set_fan<P: PortIo>(io: &mut P, id: &str, target: FanTarget) -> Result<()> {
    let rest = id
        .strip_prefix("sio:")
        .ok_or_else(|| anyhow::anyhow!("not a Super I/O fan id: {id}"))?;
    let (chip_tag, ch_str) = rest
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("malformed Super I/O fan id: {id}"))?;
    let channel: usize = ch_str
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid Super I/O fan channel: {id}"))?;

    let chip = detect(io)
        .filter(|c| c.name == chip_tag)
        .ok_or_else(|| anyhow::anyhow!("Motherboard Super I/O chip {chip_tag} is not present."))?;

    match chip.family {
        ChipFamily::NuvotonNct67xx => set_nct67xx_fan(io, chip, channel, target),
        ChipFamily::NuvotonNct668x => {
            bail!(
                "Direct PWM writes on {} require the Linux nct6683 kernel driver to avoid EC contention.",
                chip.name
            )
        }
        ChipFamily::IteIt87xx => set_ite_fan(io, chip, channel, target),
    }
}

fn sio_read<P: PortIo>(io: &mut P, addr: u16, data: u16, reg: u8) -> Result<u8> {
    io.outb(addr, reg)?;
    io.inb(data)
}

fn sio_write<P: PortIo>(io: &mut P, addr: u16, data: u16, reg: u8, val: u8) -> Result<()> {
    io.outb(addr, reg)?;
    io.outb(data, val)
}

fn probe_nuvoton<P: PortIo>(io: &mut P, addr: u16, data: u16) -> Option<DetectedChip> {
    // Enter Nuvoton/Winbond extended function mode: write 0x87 twice.
    io.outb(addr, 0x87).ok()?;
    io.outb(addr, 0x87).ok()?;

    let id_hi = sio_read(io, addr, data, 0x20).ok()?;
    let id_lo = sio_read(io, addr, data, 0x21).ok()?;
    let chip_id = u16::from_be_bytes([id_hi, id_lo]);

    let matched = match chip_id {
        0xD428 | 0xD429 => Some((ChipFamily::NuvotonNct67xx, "nct6798")),
        _ => match chip_id & 0xFFF0 {
            0xB470 => Some((ChipFamily::NuvotonNct67xx, "nct6775")),
            0xC330 => Some((ChipFamily::NuvotonNct67xx, "nct6776")),
            0xC560 => Some((ChipFamily::NuvotonNct67xx, "nct6779")),
            0xC800 => Some((ChipFamily::NuvotonNct67xx, "nct6791")),
            0xC910 => Some((ChipFamily::NuvotonNct67xx, "nct6792")),
            0xD120 => Some((ChipFamily::NuvotonNct67xx, "nct6793")),
            0xD350 => Some((ChipFamily::NuvotonNct67xx, "nct6795")),
            0xD420 => Some((ChipFamily::NuvotonNct67xx, "nct6796")),
            0xD450 => Some((ChipFamily::NuvotonNct67xx, "nct6797")),
            0xD800 => Some((ChipFamily::NuvotonNct67xx, "nct6799")),
            0xC730 => Some((ChipFamily::NuvotonNct668x, "nct6683")),
            0xD590 => Some((ChipFamily::NuvotonNct668x, "nct6687")),
            _ => None,
        },
    };

    let result = if let Some((family, name)) = matched {
        // Logical Device 0x0B = Hardware Monitor / EC.
        let base_addr = (|| -> Result<u16> {
            sio_write(io, addr, data, 0x07, 0x0B)?;
            let active = sio_read(io, addr, data, 0x30)?;
            if active & 0x01 == 0 {
                return Ok(0);
            }
            let hi = sio_read(io, addr, data, 0x60)?;
            let lo = sio_read(io, addr, data, 0x61)?;
            Ok(u16::from_be_bytes([hi, lo]))
        })()
        .unwrap_or(0);
        (base_addr >= 0x0100 && base_addr != 0xFFFF).then_some(DetectedChip {
            family,
            name,
            chip_id,
            base_addr,
        })
    } else {
        None
    };

    // Exit extended function mode.
    let _ = io.outb(addr, 0xAA);
    result
}

fn probe_ite<P: PortIo>(io: &mut P, addr: u16, data: u16) -> Option<DetectedChip> {
    // Enter ITE MB PnP mode.
    let key: [u8; 4] = if addr == 0x2E {
        [0x87, 0x01, 0x55, 0x55]
    } else {
        [0x87, 0x01, 0x55, 0xAA]
    };
    for byte in key {
        io.outb(addr, byte).ok()?;
    }

    let id_hi = sio_read(io, addr, data, 0x20).ok()?;
    let id_lo = sio_read(io, addr, data, 0x21).ok()?;
    let chip_id = u16::from_be_bytes([id_hi, id_lo]);

    let name = match chip_id {
        0x8655 => Some("it8655"),
        0x8665 => Some("it8665"),
        0x8686 => Some("it8686"),
        0x8688 => Some("it8688"),
        0x8689 => Some("it8689"),
        0x8728 => Some("it8728"),
        0x8792 => Some("it8792"),
        0x8795 => Some("it8795"),
        _ => None,
    };

    let result = if let Some(name) = name {
        // Logical Device 0x04 = Environment Controller.
        let base_addr = (|| -> Result<u16> {
            sio_write(io, addr, data, 0x07, 0x04)?;
            let active = sio_read(io, addr, data, 0x30)?;
            if active & 0x01 == 0 {
                return Ok(0);
            }
            let hi = sio_read(io, addr, data, 0x60)?;
            let lo = sio_read(io, addr, data, 0x61)?;
            Ok(u16::from_be_bytes([hi, lo]))
        })()
        .unwrap_or(0);
        (base_addr >= 0x0100 && base_addr != 0xFFFF).then_some(DetectedChip {
            family: ChipFamily::IteIt87xx,
            name,
            chip_id,
            base_addr,
        })
    } else {
        None
    };

    // Exit ITE PnP mode.
    let _ = sio_write(io, addr, data, 0x02, 0x02);
    result
}

// ---------------------------------------------------------------------------
// Nuvoton NCT6775 / NCT679x (banked HWM at base + 5 / base + 6)
// ---------------------------------------------------------------------------

fn nct67_read<P: PortIo>(io: &mut P, base: u16, reg: u16) -> Result<u8> {
    let bank = (reg >> 8) as u8;
    let index = (reg & 0xFF) as u8;
    let addr = base + 5;
    let data = base + 6;
    io.outb(addr, 0x4E)?;
    io.outb(data, bank)?;
    io.outb(addr, index)?;
    io.inb(data)
}

fn nct67_write<P: PortIo>(io: &mut P, base: u16, reg: u16, value: u8) -> Result<()> {
    let bank = (reg >> 8) as u8;
    let index = (reg & 0xFF) as u8;
    let addr = base + 5;
    let data = base + 6;
    io.outb(addr, 0x4E)?;
    io.outb(data, bank)?;
    io.outb(addr, index)?;
    io.outb(data, value)
}

/// Standard NCT679x fan RPM register pairs (high byte, low byte) and PWM control
/// registers (mode register, duty register).
const NCT67_FANS: [(u16, u16, u16, u16, &str); 6] = [
    (0x4C0, 0x4C1, 0x102, 0x109, "Case Fan 1"),
    (0x4C2, 0x4C3, 0x202, 0x209, "CPU Fan"),
    (0x4C4, 0x4C5, 0x302, 0x309, "Case Fan 2"),
    (0x4C6, 0x4C7, 0x802, 0x809, "Case Fan 3"),
    (0x4C8, 0x4C9, 0x902, 0x909, "Case Fan 4"),
    (0x4CA, 0x4CB, 0xA02, 0xA09, "Case Fan 5"),
];

fn read_nct67xx_fans<P: PortIo>(io: &mut P, chip: DetectedChip) -> Vec<HostFanControl> {
    let mut out = Vec::new();
    for (idx, &(rpm_hi, rpm_lo, mode_reg, pwm_reg, label)) in NCT67_FANS.iter().enumerate() {
        let Ok(hi) = nct67_read(io, chip.base_addr, rpm_hi) else {
            continue;
        };
        let Ok(lo) = nct67_read(io, chip.base_addr, rpm_lo) else {
            continue;
        };
        let raw_rpm = u16::from_be_bytes([hi, lo]);
        if raw_rpm == 0 || raw_rpm == 0xFFFF || raw_rpm > 20_000 {
            continue;
        }
        let pwm = nct67_read(io, chip.base_addr, pwm_reg).ok();
        let mode_byte = nct67_read(io, chip.base_addr, mode_reg).ok();
        let percent = pwm.map(|v| super::pwm_to_percent(u64::from(v)));
        let mode = match mode_byte.map(|b| (b >> 4) & 0x07) {
            Some(0) => {
                if percent.is_some_and(|p| p >= 100) {
                    FanMode::Full
                } else {
                    FanMode::Manual
                }
            }
            _ => FanMode::Auto,
        };
        out.push(HostFanControl {
            id: format!("sio:{}:{idx}", chip.name),
            label: label.to_owned(),
            rpm: Some(u32::from(raw_rpm)),
            percent,
            target_percent: (mode != FanMode::Auto).then_some(percent).flatten(),
            min_rpm: None,
            max_rpm: None,
            mode,
            controllable: true,
        });
    }
    out
}

fn set_nct67xx_fan<P: PortIo>(
    io: &mut P,
    chip: DetectedChip,
    channel: usize,
    target: FanTarget,
) -> Result<()> {
    let &(_, _, mode_reg, pwm_reg, _) = NCT67_FANS
        .get(channel)
        .ok_or_else(|| anyhow::anyhow!("Invalid NCT67xx fan channel {channel}"))?;
    let cur_mode = nct67_read(io, chip.base_addr, mode_reg)?;
    match target {
        FanTarget::Auto => {
            // SmartFan IV (mode 5 in bits 6:4).
            let next = (cur_mode & !0x70) | (5 << 4);
            nct67_write(io, chip.base_addr, mode_reg, next)?;
        }
        FanTarget::Percent(pct) => {
            let next = cur_mode & !0x70; // Manual mode (0 in bits 6:4)
            nct67_write(io, chip.base_addr, mode_reg, next)?;
            nct67_write(io, chip.base_addr, pwm_reg, super::percent_to_pwm(pct))?;
        }
        FanTarget::Full => {
            let next = cur_mode & !0x70;
            nct67_write(io, chip.base_addr, mode_reg, next)?;
            nct67_write(io, chip.base_addr, pwm_reg, 255)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Nuvoton NCT6683D / NCT6687D (EC pages at base + 4..7)
// ---------------------------------------------------------------------------

fn nct66_read<P: PortIo>(io: &mut P, base: u16, addr: u16) -> Result<u8> {
    let page = (addr >> 8) as u8;
    let index = (addr & 0xFF) as u8;
    io.outb(base + 4, 0xFF)?;
    io.outb(base + 5, page)?;
    io.outb(base + 6, index)?;
    io.inb(base + 7)
}

fn read_nct668x_fans<P: PortIo>(io: &mut P, chip: DetectedChip) -> Vec<HostFanControl> {
    // NCT6683/NCT6687 EC fan RPM registers start at 0x140 (2 bytes each, up to 8 fans)
    // and PWM duty registers at 0x160 (1 byte each).
    const LABELS: [&str; 8] = [
        "CPU Fan",
        "Pump Fan",
        "Case Fan 1",
        "Case Fan 2",
        "Case Fan 3",
        "Case Fan 4",
        "Case Fan 5",
        "Case Fan 6",
    ];
    let mut out = Vec::new();
    for (idx, &label) in LABELS.iter().enumerate() {
        let reg = 0x140 + (idx as u16) * 2;
        let Ok(hi) = nct66_read(io, chip.base_addr, reg) else {
            continue;
        };
        let Ok(lo) = nct66_read(io, chip.base_addr, reg + 1) else {
            continue;
        };
        let rpm = u16::from_be_bytes([hi, lo]);
        if rpm == 0 || rpm == 0xFFFF || rpm > 20_000 {
            continue;
        }
        let percent = nct66_read(io, chip.base_addr, 0x160 + idx as u16)
            .ok()
            .map(|v| super::pwm_to_percent(u64::from(v)));
        out.push(HostFanControl {
            id: format!("sio:{}:{idx}", chip.name),
            label: label.to_owned(),
            rpm: Some(u32::from(rpm)),
            percent,
            target_percent: None,
            min_rpm: None,
            max_rpm: None,
            mode: FanMode::Auto,
            controllable: false,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// ITE IT86xx / IT87xx (EC at base + 5 / base + 6)
// ---------------------------------------------------------------------------

fn ite_read<P: PortIo>(io: &mut P, base: u16, reg: u8) -> Result<u8> {
    io.outb(base + 5, reg)?;
    io.inb(base + 6)
}

fn ite_write<P: PortIo>(io: &mut P, base: u16, reg: u8, val: u8) -> Result<()> {
    io.outb(base + 5, reg)?;
    io.outb(base + 6, val)
}

/// (tach_lo, tach_hi, pwm_ctrl, pwm_duty, default_label)
const ITE_FANS: [(u8, u8, u8, u8, &str); 5] = [
    (0x0D, 0x18, 0x15, 0x63, "CPU Fan"),
    (0x0E, 0x19, 0x16, 0x6B, "Case Fan 1"),
    (0x0F, 0x1A, 0x17, 0x73, "Case Fan 2"),
    (0x80, 0x81, 0x7F, 0x7B, "Case Fan 3"),
    (0x82, 0x83, 0xA7, 0xA3, "Case Fan 4"),
];

fn read_ite_fans<P: PortIo>(io: &mut P, chip: DetectedChip) -> Vec<HostFanControl> {
    let mut out = Vec::new();
    for (idx, &(lo_reg, hi_reg, ctrl_reg, duty_reg, label)) in ITE_FANS.iter().enumerate() {
        let Ok(lo) = ite_read(io, chip.base_addr, lo_reg) else {
            continue;
        };
        let Ok(hi) = ite_read(io, chip.base_addr, hi_reg) else {
            continue;
        };
        let count = u16::from_be_bytes([hi, lo]);
        if count == 0 || count == 0xFFFF {
            continue;
        }
        let rpm = (1_350_000u32 / u32::from(count)).min(25_000);
        if rpm == 0 || rpm > 20_000 {
            continue;
        }
        let duty = ite_read(io, chip.base_addr, duty_reg).ok();
        let ctrl = ite_read(io, chip.base_addr, ctrl_reg).ok();
        let percent = duty.map(|v| super::pwm_to_percent(u64::from(v)));
        let is_auto = ctrl.is_none_or(|b| (b & 0x80) != 0);
        let mode = if is_auto {
            FanMode::Auto
        } else if percent.is_some_and(|p| p >= 100) {
            FanMode::Full
        } else {
            FanMode::Manual
        };
        out.push(HostFanControl {
            id: format!("sio:{}:{idx}", chip.name),
            label: label.to_owned(),
            rpm: Some(rpm),
            percent,
            target_percent: (!is_auto).then_some(percent).flatten(),
            min_rpm: None,
            max_rpm: None,
            mode,
            controllable: true,
        });
    }
    out
}

fn set_ite_fan<P: PortIo>(
    io: &mut P,
    chip: DetectedChip,
    channel: usize,
    target: FanTarget,
) -> Result<()> {
    let &(_, _, ctrl_reg, duty_reg, _) = ITE_FANS
        .get(channel)
        .ok_or_else(|| anyhow::anyhow!("Invalid ITE fan channel {channel}"))?;
    let cur = ite_read(io, chip.base_addr, ctrl_reg)?;
    match target {
        FanTarget::Auto => {
            // Bit 7 = 1 enables SmartGuardian automatic mode.
            ite_write(io, chip.base_addr, ctrl_reg, cur | 0x80)?;
        }
        FanTarget::Percent(pct) => {
            // Bit 7 = 0 selects software PWM mode.
            ite_write(io, chip.base_addr, ctrl_reg, cur & !0x80)?;
            ite_write(io, chip.base_addr, duty_reg, super::percent_to_pwm(pct))?;
        }
        FanTarget::Full => {
            ite_write(io, chip.base_addr, ctrl_reg, cur & !0x80)?;
            ite_write(io, chip.base_addr, duty_reg, 255)?;
        }
    }
    Ok(())
}

/// Linux `/dev/port` implementation of [`PortIo`], used only as a fallback when
/// no kernel `hwmon` driver is loaded and `/dev/port` is accessible.
#[cfg(target_os = "linux")]
pub(crate) struct DevPort {
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
impl DevPort {
    pub(crate) fn open() -> Option<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/port")
            .ok()?;
        Some(Self { file })
    }
}

#[cfg(target_os = "linux")]
impl PortIo for DevPort {
    fn inb(&mut self, port: u16) -> Result<u8> {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 1];
        self.file.read_exact_at(&mut buf, u64::from(port))?;
        Ok(buf[0])
    }

    fn outb(&mut self, port: u16, value: u8) -> Result<()> {
        use std::os::unix::fs::FileExt;
        self.file.write_all_at(&[value], u64::from(port))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    struct MockNct6798 {
        sio_reg: u8,
        sio_ldn: u8,
        sio_unlocked: bool,
        unlock_step: u8,
        hwm_reg: u8,
        hwm_bank: u8,
        hwm: HashMap<u16, u8>,
    }

    impl MockNct6798 {
        fn new() -> Self {
            let mut hwm = HashMap::new();
            // Case Fan 1 = 840 RPM (0x0348), Auto mode (5 << 4), 35% PWM (89)
            hwm.insert(0x4C0, 0x03);
            hwm.insert(0x4C1, 0x48);
            hwm.insert(0x102, 5 << 4);
            hwm.insert(0x109, 89);
            // CPU Fan = 1350 RPM (0x0546), Auto mode (5 << 4), 50% PWM (128)
            hwm.insert(0x4C2, 0x05);
            hwm.insert(0x4C3, 0x46);
            hwm.insert(0x202, 5 << 4);
            hwm.insert(0x209, 128);
            Self {
                sio_reg: 0,
                sio_ldn: 0,
                sio_unlocked: false,
                unlock_step: 0,
                hwm_reg: 0,
                hwm_bank: 0,
                hwm,
            }
        }
    }

    impl PortIo for MockNct6798 {
        fn inb(&mut self, port: u16) -> Result<u8> {
            match port {
                0x2F if self.sio_unlocked => Ok(match (self.sio_ldn, self.sio_reg) {
                    (_, 0x20) => 0xD4,
                    (_, 0x21) => 0x28, // NCT6798D
                    (0x0B, 0x30) => 0x01,
                    (0x0B, 0x60) => 0x02,
                    (0x0B, 0x61) => 0x90, // base 0x0290
                    _ => 0x00,
                }),
                0x0296 => {
                    let key = ((self.hwm_bank as u16) << 8) | self.hwm_reg as u16;
                    Ok(*self.hwm.get(&key).unwrap_or(&0))
                }
                _ => Ok(0xFF),
            }
        }

        fn outb(&mut self, port: u16, value: u8) -> Result<()> {
            match port {
                0x2E => {
                    if !self.sio_unlocked {
                        if value == 0x87 {
                            self.unlock_step += 1;
                            if self.unlock_step >= 2 {
                                self.sio_unlocked = true;
                                self.unlock_step = 0;
                            }
                        } else {
                            self.unlock_step = 0;
                        }
                    } else if value == 0xAA {
                        self.sio_unlocked = false;
                    } else {
                        self.sio_reg = value;
                    }
                }
                0x2F if self.sio_unlocked => {
                    if self.sio_reg == 0x07 {
                        self.sio_ldn = value;
                    }
                }
                0x0295 => {
                    self.hwm_reg = value;
                }
                0x0296 => {
                    if self.hwm_reg == 0x4E {
                        self.hwm_bank = value;
                    } else {
                        let key = ((self.hwm_bank as u16) << 8) | self.hwm_reg as u16;
                        self.hwm.insert(key, value);
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn nuvoton_superio_detects_reads_and_controls_cpu_and_case_fans() {
        let mut io = MockNct6798::new();
        let chip = detect(&mut io).expect("should detect NCT6798D");
        assert_eq!(chip.name, "nct6798");
        assert_eq!(chip.base_addr, 0x0290);

        let fans = list_fans(&mut io);
        assert_eq!(fans.len(), 2);
        assert_eq!(fans[0].label, "Case Fan 1");
        assert_eq!(fans[0].rpm, Some(840));
        assert_eq!(fans[0].mode, FanMode::Auto);
        assert_eq!(fans[1].label, "CPU Fan");
        assert_eq!(fans[1].rpm, Some(1350));
        assert_eq!(fans[1].percent, Some(50));

        set_fan(&mut io, "sio:nct6798:1", FanTarget::Percent(75)).unwrap();
        let after = list_fans(&mut io);
        assert_eq!(after[1].mode, FanMode::Manual);
        assert_eq!(after[1].percent, Some(75));

        set_fan(&mut io, "sio:nct6798:1", FanTarget::Auto).unwrap();
        let restored = list_fans(&mut io);
        assert_eq!(restored[1].mode, FanMode::Auto);
    }
}
