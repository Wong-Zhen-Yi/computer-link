//! How hard this computer should work in the background, and how fast a
//! desktop it should ask for.
//!
//! A laptop on battery, or one with a 60 Hz screen, gets less out of work that
//! a desktop computer does without noticing. Whatever can do less asks here
//! instead of looking at the hardware itself.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long one look at the hardware is good for.
const FRESH_FOR: Duration = Duration::from_secs(20);

/// A screen has to be at least this fast for a desktop above 60 fps to show.
const FAST_SCREEN_HZ: u32 = 90;

/// What the budget depends on. Reading it needs the hardware; deciding from it
/// doesn't, so the rules can be tested anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    pub power: Power,
    pub cores: usize,
    /// The fastest screen's refresh rate, where it is known.
    pub screen_hz: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    /// No battery, or none this computer can see.
    Mains,
    /// A laptop that is plugged in.
    PluggedIn,
    Battery,
}

impl Machine {
    /// This computer. The screen is looked at separately, since most of the
    /// rules don't need it.
    pub fn here() -> Self {
        static LAST: Mutex<Option<(Instant, Machine)>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, machine)) = *last
            && at.elapsed() < FRESH_FOR
        {
            return machine;
        }
        let machine = Self {
            power: power(),
            cores: std::thread::available_parallelism().map_or(2, |n| n.get()),
            screen_hz: None,
        };
        *last = Some((Instant::now(), machine));
        machine
    }

    pub fn with_screen(self) -> Self {
        Self {
            screen_hz: crate::displays::fastest_hz(),
            ..self
        }
    }

    /// Why an update that nobody asked for should wait, when it should. It
    /// compiles Computer Link, which keeps every core busy for minutes.
    pub fn updates_wait(self) -> Option<&'static str> {
        (self.power == Power::Battery).then_some("it is running on battery")
    }

    /// How many compilers a background update may run at once. `None` leaves
    /// it to cargo. Half of a laptop's cores keeps it usable, and cooler.
    pub fn build_jobs(self) -> Option<usize> {
        (self.power != Power::Mains).then(|| (self.cores / 2).max(1))
    }

    /// Why a desktop asking for as many frames as it can get should settle for
    /// 60 a second, when it should.
    pub fn sixty_fps(self) -> Option<String> {
        if self.power == Power::Battery {
            return Some("this computer is on battery".into());
        }
        self.screen_hz
            .filter(|hz| *hz < FAST_SCREEN_HZ)
            .map(|hz| format!("this screen shows {hz} a second"))
    }
}

#[cfg(target_os = "linux")]
fn power() -> Power {
    supplies(std::path::Path::new("/sys/class/power_supply"))
}

/// Reads Linux's list of power supplies. A mouse or headset has a battery
/// too, with the scope `Device`.
#[cfg(any(target_os = "linux", test))]
fn supplies(root: &std::path::Path) -> Power {
    let mut battery = false;
    let mut draining = false;
    let mut plugged_in = false;
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let read = |name: &str| {
            std::fs::read_to_string(entry.path().join(name))
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        };
        match read("type").as_str() {
            "Battery" if read("scope") != "Device" => {
                battery = true;
                draining |= read("status") == "Discharging";
            }
            "Mains" | "USB" => plugged_in |= read("online") == "1",
            _ => {}
        }
    }
    match (battery, draining && !plugged_in) {
        (false, _) => Power::Mains,
        (true, false) => Power::PluggedIn,
        (true, true) => Power::Battery,
    }
}

#[cfg(windows)]
fn power() -> Power {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    /// `BatteryFlag`: no battery, and one whose state is unknown.
    const NONE: u8 = 128;
    const UNKNOWN: u8 = 255;

    // SAFETY: plain data, filled in by the call.
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return Power::Mains;
    }
    match (status.BatteryFlag, status.ACLineStatus) {
        (UNKNOWN, _) => Power::Mains,
        (flag, _) if flag & NONE != 0 => Power::Mains,
        (_, 0) => Power::Battery,
        _ => Power::PluggedIn,
    }
}

#[cfg(target_os = "macos")]
fn power() -> Power {
    std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .output()
        .map_or(Power::Mains, |output| {
            pmset(&String::from_utf8_lossy(&output.stdout))
        })
}

#[cfg(any(target_os = "macos", test))]
fn pmset(text: &str) -> Power {
    if !text.contains("InternalBattery") {
        Power::Mains
    } else if text.contains("'Battery Power'") {
        Power::Battery
    } else {
        Power::PluggedIn
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn power() -> Power {
    Power::Mains
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(power: Power, screen_hz: Option<u32>) -> Machine {
        Machine {
            power,
            cores: 8,
            screen_hz,
        }
    }

    #[test]
    fn a_desktop_computer_does_everything() {
        let machine = machine(Power::Mains, Some(144));
        assert_eq!(machine.updates_wait(), None);
        assert_eq!(machine.build_jobs(), None);
        assert_eq!(machine.sixty_fps(), None);
    }

    #[test]
    fn a_plugged_in_laptop_builds_gently() {
        let laptop = machine(Power::PluggedIn, Some(60));
        assert_eq!(laptop.updates_wait(), None);
        assert_eq!(laptop.build_jobs(), Some(4));
        assert!(laptop.sixty_fps().unwrap().contains("60"));
        assert_eq!(
            Machine { cores: 1, ..laptop }.build_jobs(),
            Some(1),
            "never none"
        );
        assert_eq!(machine(Power::PluggedIn, None).sixty_fps(), None);
    }

    #[test]
    fn battery_puts_off_what_can_wait() {
        let laptop = machine(Power::Battery, Some(165));
        assert!(laptop.updates_wait().is_some());
        assert!(laptop.sixty_fps().unwrap().contains("battery"));
    }

    #[test]
    fn linux_power_supplies() {
        let root = tempfile::tempdir().unwrap();
        let add = |name: &str, files: &[(&str, &str)]| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, text) in files {
                std::fs::write(dir.join(file), format!("{text}\n")).unwrap();
            }
        };
        assert_eq!(supplies(root.path()), Power::Mains);
        add(
            "mouse",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
            ],
        );
        assert_eq!(supplies(root.path()), Power::Mains, "a mouse is no laptop");
        add("BAT0", &[("type", "Battery"), ("status", "Discharging")]);
        assert_eq!(supplies(root.path()), Power::Battery);
        add("AC", &[("type", "Mains"), ("online", "1")]);
        assert_eq!(supplies(root.path()), Power::PluggedIn);
        add("AC", &[("online", "0")]);
        assert_eq!(supplies(root.path()), Power::Battery);
        assert_eq!(supplies(&root.path().join("none")), Power::Mains);
    }

    #[test]
    fn mac_power_source() {
        let on = |source: &str, battery: bool| {
            let line = if battery {
                " -InternalBattery-0 (id=1)\t80%; discharging;"
            } else {
                ""
            };
            pmset(&format!("Now drawing from '{source}'\n{line}"))
        };
        assert_eq!(on("AC Power", false), Power::Mains);
        assert_eq!(on("AC Power", true), Power::PluggedIn);
        assert_eq!(on("Battery Power", true), Power::Battery);
    }
}
