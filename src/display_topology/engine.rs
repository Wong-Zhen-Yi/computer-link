//! The rules of Choose Monitor: a change counts down and goes back unless it
//! is kept, a preset counts down before it is applied, and only one of those
//! happens at a time. The same on every platform; [`Desktop`] is what differs.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};

use super::order::{self, Place};
use super::presets::{self, PresetFile};
use super::{
    DisplayCommand, DisplayModeInfo, DisplayPosition, DisplayState, PendingChange, TopologyMonitor,
    TopologyPreset,
};

/// A change goes back after this many seconds unless it is kept.
const CHANGE_SECS: u32 = 15;
/// A preset waits this many seconds, then applies unless it is cancelled.
const PRESET_SECS: u32 = 5;
/// How often to try putting a preset back after sleep, a tick apart.
const WAKE_ATTEMPTS: u32 = 8;
/// Tries in a row that found nothing to do, after which it has settled.
const WAKE_SETTLED: u32 = 3;

const READY: &str = "Ready when you are.";
pub(super) const PRESET_FAILED: &str = "Could not switch preset";
const CHECK: &str = "Check your displays, then keep the change.";

/// The displays of one kind of computer. The methods that change something
/// answer whether they did, and one that fails leaves the desktop as it was.
pub trait Desktop {
    /// All it takes to put the desktop back.
    type Layout;

    /// Why displays can't be changed here, where they can't.
    const READ_ONLY: Option<&'static str> = None;
    /// Whether a preset can be put back after sleep.
    const WAKES: bool = false;

    /// Connected displays, on or off. `refresh` looks for new ones and
    /// forgets what was remembered about the others.
    fn read(&mut self, refresh: bool) -> Result<Vec<TopologyMonitor>>;
    fn layout(&mut self) -> Result<Self::Layout>;
    /// Turns on exactly the displays at `paths`.
    fn select(&mut self, paths: &[String]) -> Result<bool>;
    fn arrange(&mut self, positions: &[DisplayPosition]) -> Result<bool>;
    fn set_mode(&mut self, path: &str, mode: &DisplayModeInfo) -> Result<bool>;
    /// Makes the last change permanent, or fails when it isn't in place.
    fn keep(&mut self) -> Result<()> {
        Ok(())
    }
    fn restore(&mut self, layout: &Self::Layout) -> Result<()>;
    /// Shows each display's number on it, and says what happened.
    fn identify(&mut self) -> Result<String>;
    fn open_settings(&mut self) -> Result<()>;
    /// Like [`select`](Self::select) and [`keep`](Self::keep) in one, while
    /// the displays may still be coming back from sleep.
    fn wake(&mut self, _paths: &[String]) -> Result<bool> {
        Ok(false)
    }
}

/// A change that goes back unless it is kept.
struct Change<L> {
    before: L,
    /// Displays were turned on or off, so the active preset no longer holds.
    screens: bool,
    preset: Option<TopologyPreset>,
}

pub struct Engine<D: Desktop> {
    desktop: D,
    presets: PathBuf,
    countdown: Countdown,
    change: Option<Change<D::Layout>>,
    queued: Option<TopologyPreset>,
    message: String,
    monitors: Vec<TopologyMonitor>,
    /// The displays were read, and that worked.
    readable: bool,
    looked: bool,
    wake_attempts: u32,
    wake_settled: u32,
}

impl<D: Desktop> Engine<D> {
    pub fn new(desktop: D, presets: PathBuf) -> Self {
        Self {
            desktop,
            presets,
            countdown: Countdown::default(),
            change: None,
            queued: None,
            message: D::READ_ONLY.unwrap_or(READY).into(),
            monitors: Vec::new(),
            readable: false,
            looked: false,
            wake_attempts: 0,
            wake_settled: 0,
        }
    }

    /// Whether [`tick`](Self::tick) has anything to do.
    pub fn counting(&self) -> bool {
        self.change.is_some() || self.queued.is_some() || self.wake_attempts > 0
    }

    pub fn execute(&mut self, command: DisplayCommand) -> Result<DisplayState> {
        match command {
            DisplayCommand::State => self.look(false),
            // A poll during a countdown answers from the last look.
            DisplayCommand::Status if self.looked => {}
            DisplayCommand::Status => self.look(false),
            DisplayCommand::Refresh => {
                self.message = D::READ_ONLY.unwrap_or(READY).into();
                self.look(true);
            }
            DisplayCommand::Identify => {
                self.message = self
                    .desktop
                    .identify()
                    .unwrap_or_else(|e| format!("Could not identify displays: {e:#}"));
                self.look(false);
            }
            DisplayCommand::OpenSettings => {
                self.desktop.open_settings()?;
                self.message = "Opened display settings.".into();
                self.look(false);
            }
            DisplayCommand::SavePreset { name, replace } => {
                self.look(false);
                self.save_preset(&name, replace)?;
            }
            DisplayCommand::Keep => {
                self.keep()?;
                self.look(false);
            }
            DisplayCommand::Revert => {
                self.revert();
                self.look(false);
            }
            DisplayCommand::RestoreWake => {
                if D::WAKES {
                    self.wake_attempts = WAKE_ATTEMPTS;
                    self.wake_settled = 0;
                    self.message = "Wake restore scheduled.".into();
                    self.look(true);
                } else {
                    self.message =
                        "Wake restore is only available on a Windows Computer Link host.".into();
                    self.look(false);
                }
            }
            DisplayCommand::Preset { name } => {
                self.ready_to_change()?;
                self.queue(&name)?;
            }
            DisplayCommand::Selection { paths } => {
                self.ready_to_change()?;
                let before = self.desktop.layout()?;
                let changed = self.desktop.select(&paths)?;
                self.changed(changed, before, true, "This layout is already active.");
            }
            DisplayCommand::Arrange { positions } => {
                self.ready_to_change()?;
                let before = self.desktop.layout()?;
                let changed = self.desktop.arrange(&positions)?;
                let same = "Displays are already in that arrangement.";
                self.changed(changed, before, false, same);
            }
            DisplayCommand::Mode {
                path,
                width,
                height,
                hz,
                interlaced,
            } => {
                self.ready_to_change()?;
                let mode = DisplayModeInfo {
                    width,
                    height,
                    hz,
                    interlaced,
                };
                let before = self.desktop.layout()?;
                let changed = self.desktop.set_mode(&path, &mode)?;
                self.changed(changed, before, false, "That mode is already active.");
            }
        }
        Ok(self.state())
    }

    /// Runs whatever a countdown has reached.
    pub fn tick(&mut self) {
        if self.queued.is_some() {
            if self.countdown.over() {
                if let Err(e) = self.apply_queued() {
                    log::warn!("could not switch preset: {e:#}");
                    self.message = format!("{PRESET_FAILED}: {e:#}");
                }
                self.look(false);
            }
        } else if self.change.is_some() {
            if self.countdown.over() {
                self.revert();
                // The next poll answers from this.
                self.look(false);
            }
        } else if self.wake_attempts > 0 {
            self.wake_attempts -= 1;
            self.wake();
        }
    }

    fn look(&mut self, refresh: bool) {
        self.looked = true;
        match self.desktop.read(refresh) {
            Ok(monitors) => {
                self.monitors = monitors;
                self.readable = true;
            }
            Err(e) => {
                self.monitors.clear();
                self.readable = false;
                self.message = format!("{e:#}");
            }
        }
    }

    fn state(&self) -> DisplayState {
        let PresetFile {
            presets, active, ..
        } = presets::load(&self.presets);
        DisplayState {
            supported: super::supported(),
            mutable: self.readable && D::READ_ONLY.is_none(),
            monitors: self.monitors.clone(),
            presets,
            active_preset: active,
            pending: self.pending(),
            message: self.message.clone(),
        }
    }

    fn pending(&self) -> Option<PendingChange> {
        let detail = match &self.queued {
            Some(preset) => format!("Switching to {}", preset.name),
            None if self.change.is_some() => CHECK.into(),
            None => return None,
        };
        Some(PendingChange {
            seconds: self.countdown.remaining_secs(),
            delayed: self.queued.is_some(),
            detail,
        })
    }

    fn ready_to_change(&mut self) -> Result<()> {
        if let Some(why) = D::READ_ONLY {
            bail!(why);
        }
        ensure!(
            self.change.is_none() && self.queued.is_none(),
            "Finish or cancel the current display change first."
        );
        Ok(())
    }

    /// Starts the countdown on a change that was just made.
    fn changed(&mut self, changed: bool, before: D::Layout, screens: bool, same: &str) {
        if changed {
            self.change = Some(Change {
                before,
                screens,
                preset: None,
            });
            self.countdown.start(CHANGE_SECS);
            self.message = CHECK.into();
        } else {
            self.message = same.into();
        }
        self.look(false);
    }

    fn queue(&mut self, name: &str) -> Result<()> {
        self.look(false);
        let presets = presets::load(&self.presets);
        let preset = presets
            .find(name)
            .context("This preset no longer exists.")?;
        for path in &preset.paths {
            ensure!(
                self.monitors
                    .iter()
                    .any(|m| m.path.eq_ignore_ascii_case(path)),
                "A display in this preset is not connected. Connect it and try again."
            );
        }
        self.message = format!("Switching to {} in five seconds.", preset.name);
        self.queued = Some(preset.clone());
        self.countdown.start(PRESET_SECS);
        Ok(())
    }

    fn apply_queued(&mut self) -> Result<()> {
        let preset = self.queued.take().context("No preset is waiting.")?;
        self.countdown.stop();
        let before = self.desktop.layout()?;
        let places = presets::load(&self.presets).places(&preset.name).to_vec();
        let mut changed = self.desktop.select(&preset.paths)?;
        match self.put_in_order(&places) {
            Ok(moved) => changed |= moved,
            // Where displays go must never decide whether they can be turned on.
            Err(e) if changed => log::warn!("the displays are on, but not where they were: {e:#}"),
            Err(e) => return Err(e),
        }
        if !changed {
            self.set_active(&preset.name)?;
            self.message = format!("Preset active: {}", preset.name);
            return Ok(());
        }
        self.change = Some(Change {
            before,
            screens: true,
            preset: Some(preset),
        });
        self.keep()
    }

    fn put_in_order(&mut self, places: &[Place]) -> Result<bool> {
        if places.is_empty() {
            return Ok(false);
        }
        let on = order::places(&self.desktop.read(false)?);
        self.desktop.arrange(&order::fit(&on, places))
    }

    fn keep(&mut self) -> Result<()> {
        if self.change.is_none() {
            return Ok(());
        }
        if let Err(e) = self.desktop.keep() {
            self.revert();
            return Err(e);
        }
        let change = self.change.take().expect("checked above");
        self.countdown.stop();
        self.message = match &change.preset {
            Some(preset) => format!("Preset active: {}", preset.name),
            None => "Display changes saved.".into(),
        };
        if change.screens {
            let name = change.preset.map(|preset| preset.name).unwrap_or_default();
            if let Err(e) = self.set_active(&name) {
                self.message =
                    format!("Layout saved, but the active preset could not be updated: {e:#}");
            }
        }
        Ok(())
    }

    fn revert(&mut self) {
        self.countdown.stop();
        if self.queued.take().is_some() {
            self.message = "Preset switch canceled. Your displays are unchanged.".into();
        } else if let Some(change) = self.change.take() {
            self.message = match self.desktop.restore(&change.before) {
                Ok(()) => "Previous display layout restored.".into(),
                Err(e) => format!("Could not restore the previous layout: {e:#}"),
            };
        }
    }

    fn save_preset(&mut self, name: &str, replace: bool) -> Result<()> {
        let name = presets::valid_name(name)?;
        let places = order::places(&self.monitors);
        ensure!(
            !places.is_empty(),
            "Enable at least one display before saving a preset."
        );
        let mut file = presets::load(&self.presets);
        file.put(name.clone(), places, replace)?;
        presets::store(&self.presets, &file)?;
        self.message = format!("Saved preset \"{name}\".");
        Ok(())
    }

    fn set_active(&self, name: &str) -> Result<()> {
        let mut file = presets::load(&self.presets);
        file.active = name.into();
        presets::store(&self.presets, &file)
    }

    fn wake(&mut self) {
        let file = presets::load(&self.presets);
        let Some(preset) = file.find(&file.active) else {
            self.wake_attempts = 0;
            return;
        };
        match self.desktop.wake(&preset.paths) {
            Ok(true) => {
                self.wake_settled = 0;
                self.message = "Preset restored after wake.".into();
                self.look(false);
            }
            Ok(false) => {
                self.wake_settled += 1;
                if self.wake_settled >= WAKE_SETTLED {
                    self.wake_attempts = 0;
                }
            }
            Err(_) => self.wake_settled = 0,
        }
    }
}

#[derive(Debug, Default)]
struct Countdown {
    secs: u32,
    started: Option<Instant>,
}

impl Countdown {
    fn start(&mut self, secs: u32) {
        self.secs = secs;
        self.started = Some(Instant::now());
    }

    fn stop(&mut self) {
        self.started = None;
    }

    fn remaining_secs(&self) -> u32 {
        self.started.map_or(0, |started| {
            let left = f64::from(self.secs) - started.elapsed().as_secs_f64();
            left.ceil().max(0.0) as u32
        })
    }

    fn over(&self) -> bool {
        self.started.is_some() && self.remaining_secs() == 0
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Two displays, "A" and "B", that go where they are told.
    #[derive(Default)]
    struct Fake {
        /// Displays that are on, and where.
        on: Vec<(String, i32)>,
        fails: bool,
        wakes: Vec<bool>,
    }

    impl Desktop for Fake {
        type Layout = Vec<(String, i32)>;
        const WAKES: bool = true;

        fn read(&mut self, _: bool) -> Result<Vec<TopologyMonitor>> {
            Ok(["A", "B"]
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let at = self.on.iter().find(|(on, _)| on == name);
                    TopologyMonitor {
                        path: (*name).into(),
                        capture_name: (*name).into(),
                        label: (*name).into(),
                        connection: String::new(),
                        number: i as u32 + 1,
                        active: at.is_some(),
                        primary: i == 0,
                        x: at.map_or(0, |(_, x)| *x),
                        y: 0,
                        width: 1920,
                        height: 1080,
                        hz: 60,
                        native_width: 1920,
                        native_height: 1080,
                        modes: Vec::new(),
                    }
                })
                .collect())
        }

        fn layout(&mut self) -> Result<Self::Layout> {
            Ok(self.on.clone())
        }

        fn select(&mut self, paths: &[String]) -> Result<bool> {
            ensure!(!self.fails, "the driver said no");
            let next: Vec<_> = paths
                .iter()
                .enumerate()
                .map(|(i, path)| (path.clone(), i as i32 * 1920))
                .collect();
            let changed = next.len() != self.on.len();
            self.on = next;
            Ok(changed)
        }

        fn arrange(&mut self, positions: &[DisplayPosition]) -> Result<bool> {
            let mut moved = false;
            for to in positions {
                for (name, x) in &mut self.on {
                    if *name == to.path {
                        moved |= *x != to.x;
                        *x = to.x;
                    }
                }
            }
            Ok(moved)
        }

        fn set_mode(&mut self, _: &str, _: &DisplayModeInfo) -> Result<bool> {
            Ok(false)
        }

        fn keep(&mut self) -> Result<()> {
            ensure!(!self.fails, "the displays changed");
            Ok(())
        }

        fn restore(&mut self, layout: &Self::Layout) -> Result<()> {
            self.on = layout.clone();
            Ok(())
        }

        fn identify(&mut self) -> Result<String> {
            Ok("shown".into())
        }

        fn open_settings(&mut self) -> Result<()> {
            Ok(())
        }

        fn wake(&mut self, _: &[String]) -> Result<bool> {
            self.wakes.pop().context("still waking")
        }
    }

    struct Test {
        engine: Engine<Fake>,
        _dir: tempfile::TempDir,
    }

    impl Test {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let desktop = Fake {
                on: vec![("A".into(), 0), ("B".into(), 1920)],
                ..Fake::default()
            };
            Self {
                engine: Engine::new(desktop, dir.path().join("presets.json")),
                _dir: dir,
            }
        }

        fn run(&mut self, command: DisplayCommand) -> DisplayState {
            self.engine.execute(command).unwrap()
        }

        fn select(&mut self, paths: &[&str]) -> Result<DisplayState> {
            self.engine.execute(DisplayCommand::Selection {
                paths: paths.iter().map(|path| (*path).into()).collect(),
            })
        }

        fn arrange_b(&mut self, x: i32) -> DisplayState {
            self.run(DisplayCommand::Arrange {
                positions: vec![DisplayPosition {
                    path: "B".into(),
                    x,
                    y: 0,
                }],
            })
        }

        fn save(&mut self, name: &str) {
            self.run(DisplayCommand::SavePreset {
                name: name.into(),
                replace: false,
            });
        }

        /// Lets the countdown run out.
        fn wait(&mut self) {
            let secs = u64::from(self.engine.countdown.secs) + 1;
            self.engine.countdown.started = Instant::now().checked_sub(Duration::from_secs(secs));
            self.engine.tick();
        }

        fn on(state: &DisplayState) -> Vec<&str> {
            state
                .monitors
                .iter()
                .filter(|m| m.active)
                .map(|m| m.path.as_str())
                .collect()
        }
    }

    #[test]
    fn a_change_goes_back_by_itself_and_the_next_poll_says_so() {
        let mut test = Test::new();
        let state = test.select(&["A"]).unwrap();
        assert_eq!(state.pending.as_ref().unwrap().seconds, CHANGE_SECS);
        assert_eq!(Test::on(&state), ["A"]);
        assert!(test.engine.counting());

        test.wait();
        let state = test.run(DisplayCommand::Status);
        assert!(state.pending.is_none());
        assert_eq!(Test::on(&state), ["A", "B"]);
        assert!(!test.engine.counting());
    }

    #[test]
    fn a_kept_change_stays() {
        let mut test = Test::new();
        test.select(&["A"]).unwrap();
        let state = test.run(DisplayCommand::Keep);
        assert!(state.pending.is_none());
        test.engine.tick();
        assert_eq!(Test::on(&test.run(DisplayCommand::State)), ["A"]);
    }

    #[test]
    fn undo_puts_the_positions_back() {
        let mut test = Test::new();
        test.arrange_b(-1920);
        let state = test.run(DisplayCommand::Revert);
        assert_eq!(state.monitors[1].x, 1920);
    }

    #[test]
    fn one_change_at_a_time() {
        let mut test = Test::new();
        test.select(&["A"]).unwrap();
        let error = test.select(&["A", "B"]).unwrap_err().to_string();
        assert!(error.contains("Finish or cancel"), "{error}");
    }

    #[test]
    fn a_change_that_cannot_be_kept_goes_back() {
        let mut test = Test::new();
        test.select(&["A"]).unwrap();
        test.engine.desktop.fails = true;
        assert!(test.engine.execute(DisplayCommand::Keep).is_err());
        let state = test.run(DisplayCommand::State);
        assert_eq!(Test::on(&state), ["A", "B"]);
        assert!(state.pending.is_none());
    }

    #[test]
    fn a_failed_change_starts_no_countdown() {
        let mut test = Test::new();
        test.engine.desktop.fails = true;
        assert!(test.select(&["A"]).is_err());
        assert!(!test.engine.counting());
    }

    #[test]
    fn nothing_to_change_starts_no_countdown() {
        let mut test = Test::new();
        let state = test.select(&["A", "B"]).unwrap();
        assert!(state.pending.is_none());
        assert!(state.message.contains("already"), "{}", state.message);
    }

    #[test]
    fn a_preset_waits_applies_and_stays() {
        let mut test = Test::new();
        test.save("Both");
        test.select(&["A"]).unwrap();
        test.run(DisplayCommand::Keep);
        test.save("One");

        let state = test.run(DisplayCommand::Preset {
            name: "both".into(),
        });
        let pending = state.pending.as_ref().unwrap();
        assert_eq!((pending.seconds, pending.delayed), (PRESET_SECS, true));
        assert_eq!(Test::on(&state), ["A"], "not yet");

        test.wait();
        let state = test.run(DisplayCommand::Status);
        assert_eq!(Test::on(&state), ["A", "B"]);
        assert_eq!(state.active_preset, "Both");
        assert!(state.pending.is_none());
    }

    #[test]
    fn presets_of_the_same_displays_each_keep_their_order() {
        let mut test = Test::new();
        test.save("Right");
        test.arrange_b(-1920);
        test.run(DisplayCommand::Keep);
        test.save("Left");
        for (name, x) in [("right", 1920), ("LEFT", -1920), ("LEFT", -1920)] {
            test.run(DisplayCommand::Preset { name: name.into() });
            test.wait();
            let state = test.run(DisplayCommand::Status);
            assert_eq!(state.monitors[1].x, x, "{}", state.message);
            assert!(state.active_preset.eq_ignore_ascii_case(name));
            assert!(state.pending.is_none());
        }
    }

    #[test]
    fn a_preset_that_fails_says_so() {
        let mut test = Test::new();
        test.save("Both");
        test.run(DisplayCommand::Preset {
            name: "Both".into(),
        });
        test.engine.desktop.fails = true;
        test.wait();
        let state = test.run(DisplayCommand::Status);
        assert!(state.preset_failed());
        assert!(state.message.contains("the driver said no"));
        assert!(state.pending.is_none());
    }

    #[test]
    fn a_preset_can_be_cancelled() {
        let mut test = Test::new();
        test.save("Both");
        test.run(DisplayCommand::Preset {
            name: "Both".into(),
        });
        test.run(DisplayCommand::Revert);
        assert!(!test.engine.counting());
    }

    #[test]
    fn turning_a_screen_off_by_hand_leaves_the_preset_but_moving_one_does_not() {
        let mut test = Test::new();
        test.save("Both");
        assert!(test.arrange_b(-1920).pending.is_some());
        assert_eq!(test.run(DisplayCommand::Keep).active_preset, "Both");
        test.select(&["A"]).unwrap();
        assert_eq!(test.run(DisplayCommand::Keep).active_preset, "");
    }

    #[test]
    fn a_preset_with_an_unplugged_display_is_refused() {
        let mut test = Test::new();
        let mut file = PresetFile::default();
        let place = Place {
            path: "C".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        file.put("Gone".into(), vec![place], false).unwrap();
        presets::store(&test.engine.presets, &file).unwrap();
        let preset = DisplayCommand::Preset {
            name: "Gone".into(),
        };
        assert!(test.engine.execute(preset).is_err());
        assert!(!test.engine.counting());
    }

    #[test]
    fn the_first_poll_reads_the_displays() {
        // The tray asks for nothing else, and needs to know what is connected.
        let mut test = Test::new();
        assert_eq!(test.run(DisplayCommand::Status).monitors.len(), 2);
    }

    #[test]
    fn wake_restore_stops_once_nothing_is_left_to_do() {
        let mut test = Test::new();
        test.save("Both");
        // Popped from the back: restored once, then three settled looks.
        test.engine.desktop.wakes = vec![true, false, false, false, true];
        test.run(DisplayCommand::RestoreWake);
        let mut ticks = 0;
        while test.engine.counting() {
            test.engine.tick();
            ticks += 1;
        }
        assert_eq!(ticks, 4);
        assert_eq!(test.engine.desktop.wakes, [true]);
    }

    #[test]
    fn saving_a_preset_twice_needs_replace() {
        let mut test = Test::new();
        test.save("Both");
        let again = |replace| DisplayCommand::SavePreset {
            name: "both".into(),
            replace,
        };
        assert!(test.engine.execute(again(false)).is_err());
        assert!(test.engine.execute(again(true)).is_ok());
    }
}
