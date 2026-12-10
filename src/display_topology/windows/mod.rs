//! Windows CCD topology backend for Choose Monitor.

mod config;
mod identify;
mod layout;
mod modes;

pub use config::{Configuration, DisplayId, PathExt};

/// Active CCD paths as capture screens, sorted by GDI name.
pub(super) fn capture_screens() -> Vec<crate::displays::Screen> {
    let Ok(config) = config::read(true) else {
        log::debug!("CCD did not list monitors for the capture probe");
        return Vec::new();
    };
    config::to_capture_screens(&config::list(&config, true))
        .into_iter()
        .enumerate()
        .map(|(index, row)| crate::displays::Screen {
            index: index as u32,
            name: row.name,
            x: row.x,
            y: row.y,
            width: row.width,
            height: row.height,
            primary: row.primary,
        })
        .collect()
}

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};

use super::{
    Countdown, DisplayCommand, DisplayModeInfo, DisplayPosition, DisplayState,
    MANUAL_COUNTDOWN_SECS, PRESET_COUNTDOWN_SECS, PendingChange, TopologyMonitor, TopologyPreset,
    load_presets, store_presets, validate_preset_name,
};

struct Engine {
    countdown: Countdown,
    previous: Option<Configuration>,
    selected: Option<HashSet<DisplayId>>,
    pending_preset: Option<TopologyPreset>,
    queued_preset: Option<TopologyPreset>,
    mode_device: Option<String>,
    pending_mode: Option<modes::DisplayMode>,
    message: String,
    cached_modes: HashMap<String, Vec<DisplayModeInfo>>,
    /// Last full CCD listing; reused by lightweight Status polls.
    last_monitors: Vec<TopologyMonitor>,
    last_readable: bool,
    wake_attempts: u32,
    stable_wake_checks: u32,
    timer_deadline: Option<Instant>,
}

impl Engine {
    fn new() -> Self {
        Self {
            countdown: Countdown::new(),
            previous: None,
            selected: None,
            pending_preset: None,
            queued_preset: None,
            mode_device: None,
            pending_mode: None,
            message: "Ready when you are.".into(),
            cached_modes: HashMap::new(),
            last_monitors: Vec::new(),
            last_readable: false,
            wake_attempts: 0,
            stable_wake_checks: 0,
            timer_deadline: None,
        }
    }
}

fn engine() -> &'static Mutex<Engine> {
    static ENGINE: OnceLock<Mutex<Engine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let _ = super::import_monitor_chooser_presets_if_empty();
        start_timer_thread();
        Mutex::new(Engine::new())
    })
}

fn lock_engine() -> Result<std::sync::MutexGuard<'static, Engine>> {
    engine().lock().map_err(|_| {
        anyhow::anyhow!("Choose Monitor engine is unavailable after a previous failure.")
    })
}

fn start_timer_thread() {
    std::thread::Builder::new()
        .name("choose-monitor".into())
        .spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(200));
                // Skip when a command holds the lock across CCD work.
                let Ok(mut gate) = engine().try_lock() else {
                    continue;
                };
                tick(&mut gate);
            }
        })
        .ok();
}

fn tick(engine: &mut Engine) {
    if engine.queued_preset.is_some() {
        let remaining = engine.countdown.remaining_secs();
        if remaining == 0 && engine.countdown.active() {
            if let Err(e) = apply_queued_preset(engine) {
                engine.message = format!("Could not switch preset: {e:#}");
            }
        }
        return;
    }
    if engine.previous.is_none() {
        if engine.wake_attempts > 0 {
            engine.wake_attempts -= 1;
            match restore_wake(engine) {
                Ok(true) => {
                    engine.stable_wake_checks = 0;
                    engine.message = "Preset restored after wake.".into();
                }
                Ok(false) => {
                    engine.stable_wake_checks += 1;
                    if engine.stable_wake_checks >= 3 {
                        engine.wake_attempts = 0;
                    }
                }
                Err(_) => {
                    engine.stable_wake_checks = 0;
                }
            }
        }
        return;
    }
    if engine.countdown.remaining_secs() == 0 && engine.countdown.active() {
        let mut kept = false;
        let mut reverted = false;
        engine.countdown.tick(|| kept = true, || reverted = true);
        if kept {
            let _ = keep(engine);
        } else if reverted {
            let _ = revert(engine);
        }
    }
}

pub fn execute(command: DisplayCommand) -> Result<DisplayState> {
    match command {
        DisplayCommand::State => snapshot(false, None),
        DisplayCommand::Status => snapshot(true, None),
        DisplayCommand::Refresh => {
            {
                let mut gate = lock_engine()?;
                gate.cached_modes.clear();
            }
            // Clear sticky status text (e.g. Identify) so Refresh feels like a fresh read.
            snapshot(false, Some("Ready when you are.".into()))
        }
        DisplayCommand::Identify => {
            // CCD read + overlays run without holding the engine lock.
            let listed = config::read(false).map(|c| config::list(&c, true));
            let message = match &listed {
                Ok(monitors) if monitors.iter().any(|m| m.active) => {
                    identify::flash(monitors);
                    "Identify markers are on each active display.".into()
                }
                Ok(_) => "No displays to identify.".into(),
                Err(e) => format!("Could not identify displays: {e:#}"),
            };
            snapshot(false, Some(message))
        }
        DisplayCommand::OpenSettings => {
            open_display_settings()?;
            snapshot(false, Some("Opened display settings.".into()))
        }
        DisplayCommand::SavePreset { name, replace } => {
            let mut gate = lock_engine()?;
            save_preset(&mut gate, &name, replace)?;
            Ok(state_locked(&mut gate))
        }
        DisplayCommand::Keep => {
            let mut gate = lock_engine()?;
            keep(&mut gate)?;
            Ok(state_locked(&mut gate))
        }
        DisplayCommand::Revert => {
            let mut gate = lock_engine()?;
            revert(&mut gate)?;
            Ok(state_locked(&mut gate))
        }
        DisplayCommand::RestoreWake => {
            let mut gate = lock_engine()?;
            schedule_wake_restore(&mut gate);
            Ok(state_locked(&mut gate))
        }
        other => {
            let mut gate = lock_engine()?;
            ensure!(
                gate.previous.is_none() && gate.queued_preset.is_none(),
                "Finish or cancel the current display change first."
            );
            match other {
                DisplayCommand::Preset { name } => {
                    queue_preset(&mut gate, &name)?;
                    Ok(state_locked(&mut gate))
                }
                DisplayCommand::Selection { paths } => {
                    selection(&mut gate, &paths)?;
                    Ok(state_locked(&mut gate))
                }
                DisplayCommand::Mode {
                    path,
                    width,
                    height,
                    hz,
                    interlaced,
                } => {
                    set_mode(&mut gate, &path, width, height, hz, interlaced)?;
                    Ok(state_locked(&mut gate))
                }
                DisplayCommand::Arrange { positions } => {
                    arrange(&mut gate, &positions)?;
                    Ok(state_locked(&mut gate))
                }
                _ => unreachable!(),
            }
        }
    }
}

/// Read CCD topology without holding the engine mutex, then merge.
fn snapshot(status_only: bool, message: Option<String>) -> Result<DisplayState> {
    if status_only {
        // Countdown polls only need pending/message; skip QueryDisplayConfig.
        let gate = lock_engine()?;
        let file = load_presets();
        return Ok(DisplayState {
            supported: true,
            mutable: gate.last_readable,
            monitors: gate.last_monitors.clone(),
            presets: file.presets,
            active_preset: file.active,
            pending: pending_change(&gate),
            message: message.unwrap_or_else(|| gate.message.clone()),
        });
    }
    let mut cached_modes = {
        let gate = lock_engine()?;
        gate.cached_modes.clone()
    };
    let file = load_presets();
    let (monitors, readable, read_error) = match config::read(false) {
        Ok(config) => {
            let listed = config::list(&config, true);
            let monitors = listed
                .into_iter()
                .map(|m| to_topology(&mut cached_modes, m))
                .collect();
            (monitors, true, None)
        }
        Err(e) => (Vec::new(), false, Some(format!("{e:#}"))),
    };
    let mut gate = lock_engine()?;
    gate.cached_modes = cached_modes;
    gate.last_monitors = monitors.clone();
    gate.last_readable = readable;
    if let Some(message) = message {
        gate.message = message;
    } else if let Some(error) = read_error {
        gate.message = error;
    }
    Ok(DisplayState {
        supported: true,
        mutable: readable,
        monitors,
        presets: file.presets,
        active_preset: file.active,
        pending: pending_change(&gate),
        message: gate.message.clone(),
    })
}

fn state_locked(engine: &mut Engine) -> DisplayState {
    let pending = pending_change(engine);
    let file = load_presets();
    let (monitors, readable) = match config::read(false) {
        Ok(config) => {
            let listed = config::list(&config, true);
            (
                listed
                    .into_iter()
                    .map(|m| to_topology(&mut engine.cached_modes, m))
                    .collect(),
                true,
            )
        }
        Err(e) => {
            engine.message = format!("{e:#}");
            (Vec::new(), false)
        }
    };
    engine.last_monitors = monitors.clone();
    engine.last_readable = readable;
    DisplayState {
        supported: true,
        mutable: readable,
        monitors,
        presets: file.presets,
        active_preset: file.active,
        pending,
        message: engine.message.clone(),
    }
}

fn pending_change(engine: &Engine) -> Option<PendingChange> {
    if engine.previous.is_none() && engine.queued_preset.is_none() {
        None
    } else {
        Some(PendingChange {
            seconds: engine.countdown.remaining_secs(),
            delayed: engine.queued_preset.is_some(),
            detail: if let Some(preset) = &engine.queued_preset {
                format!("Switching to {}", preset.name)
            } else {
                "Check your displays, then keep the change.".into()
            },
        })
    }
}

fn to_topology(
    cached_modes: &mut HashMap<String, Vec<DisplayModeInfo>>,
    monitor: config::Monitor,
) -> TopologyMonitor {
    let modes = if monitor.active {
        let key = format!(
            "{}|{}|{}",
            monitor.device_path, monitor.desktop_name, monitor.rotation
        );
        cached_modes
            .entry(key)
            .or_insert_with(|| {
                modes::read(&monitor.desktop_name)
                    .into_iter()
                    .map(|m| m.info)
                    .collect()
            })
            .clone()
    } else {
        Vec::new()
    };
    TopologyMonitor {
        path: monitor.device_path.clone(),
        capture_name: monitor.desktop_name.clone(),
        label: monitor.name,
        connection: monitor.connection,
        number: monitor.number,
        active: monitor.active,
        primary: monitor.primary,
        x: monitor.x,
        y: monitor.y,
        width: monitor.width,
        height: monitor.height,
        hz: monitor.refresh.round() as u32,
        native_width: monitor.native_width,
        native_height: monitor.native_height,
        modes,
    }
}

fn queue_preset(engine: &mut Engine, name: &str) -> Result<()> {
    let connected = config::list(&config::read(false)?, true);
    let file = load_presets();
    let preset = file
        .presets
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow::anyhow!("This preset no longer exists."))?;
    resolve_paths(&preset.paths, &connected)?;
    engine.queued_preset = Some(preset.clone());
    engine.countdown.start(true);
    engine.timer_deadline =
        Some(Instant::now() + Duration::from_secs(PRESET_COUNTDOWN_SECS as u64));
    engine.message = format!("Switching to {} in five seconds.", preset.name);
    Ok(())
}

fn apply_queued_preset(engine: &mut Engine) -> Result<()> {
    let preset = engine
        .queued_preset
        .take()
        .ok_or_else(|| anyhow::anyhow!("No queued preset."))?;
    engine.countdown.stop();
    let result = retry(|| {
        if engine.previous.is_some() {
            revert(engine)?;
        }
        let (current, _snapshot) = config::read_settled(Duration::from_millis(config::SETTLE_MS))?;
        let connected = config::list(&current, true);
        let targets = resolve_paths(&preset.paths, &connected)?;
        preview(engine, &current, &connected, targets, Some(preset.clone()))
    });
    match result {
        Ok(()) => {
            if engine.previous.is_none() {
                finish(engine);
            }
            Ok(())
        }
        Err(e) => {
            if engine.previous.is_none() {
                finish(engine);
            } else {
                begin(engine, false);
            }
            Err(e)
        }
    }
}

fn selection(engine: &mut Engine, paths: &[String]) -> Result<()> {
    let (current, snapshot) = config::read_settled(Duration::from_millis(config::SETTLE_MS))?;
    let connected = config::list(&current, true);
    let targets = resolve_paths(paths, &connected)?;
    preview(engine, &current, &connected, targets, None)?;
    // snapshot retained as previous inside preview when changed
    let _ = snapshot;
    Ok(())
}

fn preview(
    engine: &mut Engine,
    current: &Configuration,
    _connected: &[config::Monitor],
    targets: HashSet<DisplayId>,
    preset: Option<TopologyPreset>,
) -> Result<()> {
    if targets == current.active_targets() {
        if let Some(preset) = preset {
            set_active_preset(Some(&preset))?;
            engine.message = format!("Preset active: {}", preset.name);
        } else {
            engine.message = "This layout is already active.".into();
        }
        return Ok(());
    }
    engine.previous = Some(config::read(true)?);
    engine.selected = Some(targets.clone());
    engine.pending_preset = preset.clone();
    match config::preview(current, &targets) {
        Ok(()) => {
            verify(engine)?;
            if preset.is_some() {
                keep(engine)?;
            } else {
                begin(engine, false);
            }
            Ok(())
        }
        Err(e) => {
            let _ = revert(engine);
            Err(e)
        }
    }
}

fn arrange(engine: &mut Engine, positions: &[DisplayPosition]) -> Result<()> {
    let (current, _snapshot) = config::read_settled(Duration::from_millis(config::SETTLE_MS))?;
    let before = current.clone();
    let coords: Vec<(String, i32, i32)> = positions
        .iter()
        .map(|p| (p.path.clone(), p.x, p.y))
        .collect();
    match config::apply_positions(&coords) {
        Ok(()) => {
            let after = config::read(true)?;
            ensure!(
                after.active_targets() == before.active_targets(),
                "The connected displays changed. Refresh and try again."
            );
            let moved = after.paths.iter().any(|path| {
                let Some(original) = before
                    .paths
                    .iter()
                    .find(|c| c.is_active() && c.target_id() == path.target_id())
                else {
                    return false;
                };
                if !path.is_active() {
                    return false;
                }
                let first = unsafe {
                    after.modes[config::source_mode_index(path) as usize]
                        .Anonymous
                        .sourceMode
                };
                let second = unsafe {
                    before.modes[config::source_mode_index(original) as usize]
                        .Anonymous
                        .sourceMode
                };
                first.position.x != second.position.x || first.position.y != second.position.y
            });
            if !moved {
                engine.message = "Displays are already in that arrangement.".into();
                return Ok(());
            }
            engine.previous = Some(before);
            engine.selected = Some(engine.previous.as_ref().unwrap().active_targets());
            begin(engine, false);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn set_mode(
    engine: &mut Engine,
    path: &str,
    width: u32,
    height: u32,
    hz: u32,
    interlaced: bool,
) -> Result<()> {
    let (current, _snapshot) = config::read_settled(Duration::from_millis(config::SETTLE_MS))?;
    let connected = config::list(&current, true);
    let monitor = connected
        .iter()
        .find(|m| m.active && m.device_path == path)
        .ok_or_else(|| anyhow::anyhow!("This display is no longer active."))?;
    let clones = connected
        .iter()
        .filter(|m| m.active && m.desktop_name == monitor.desktop_name)
        .count();
    ensure!(
        clones == 1,
        "Mirrored displays share a mode. Extend them in Windows first."
    );
    let mode = modes::find_mode(&monitor.desktop_name, width, height, hz, interlaced)?;
    if modes::is_current(&monitor.desktop_name, &mode) {
        return Ok(());
    }
    modes::change(&monitor.desktop_name, &mode, true)?;
    let before = config::read(true)?;
    ensure!(
        before.active_targets() == current.active_targets(),
        "The connected displays changed. Refresh and try again."
    );
    engine.previous = Some(before);
    engine.selected = Some(engine.previous.as_ref().unwrap().active_targets());
    match modes::change(&monitor.desktop_name, &mode, false) {
        Ok(()) if modes::is_current(&monitor.desktop_name, &mode) => {
            engine.pending_mode = Some(mode);
            engine.mode_device = Some(monitor.desktop_name.clone());
            begin(engine, false);
            Ok(())
        }
        _ => {
            let _ = revert(engine);
            bail!("Windows could not apply this display mode.");
        }
    }
}

fn begin(engine: &mut Engine, automatic: bool) {
    engine.countdown.start(automatic);
    engine.timer_deadline = Some(
        Instant::now()
            + Duration::from_secs(if automatic {
                PRESET_COUNTDOWN_SECS as u64
            } else {
                MANUAL_COUNTDOWN_SECS as u64
            }),
    );
    engine.message = "Check your displays, then keep the change.".into();
}

fn verify(engine: &mut Engine) -> Result<Configuration> {
    let selected = engine
        .selected
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("No pending selection."))?;
    let current = config::wait_for_targets(selected, Duration::from_millis(config::SETTLE_MS))?;
    ensure!(
        &current.active_targets() == selected,
        "Windows activated a different set of displays."
    );
    if let (Some(device), Some(mode)) = (&engine.mode_device, &engine.pending_mode) {
        ensure!(
            modes::is_current(device, mode),
            "The display mode changed before it could be saved."
        );
    }
    Ok(current)
}

fn keep(engine: &mut Engine) -> Result<()> {
    if engine.previous.is_none() {
        return Ok(());
    }
    let preset = engine.pending_preset.clone();
    let update_preset = preset.is_some()
        || engine.previous.as_ref().is_some_and(|prev| {
            engine
                .selected
                .as_ref()
                .is_some_and(|sel| prev.active_targets() != *sel)
        });
    match verify(engine).and_then(|current| config::save(&current)) {
        Ok(()) => {
            finish(engine);
            engine.message = if let Some(preset) = &preset {
                format!("Preset active: {}", preset.name)
            } else {
                "Display changes saved.".into()
            };
            if update_preset {
                if let Err(e) = set_active_preset(preset.as_ref()) {
                    engine.message =
                        format!("Layout saved, but the wake preset could not be updated: {e:#}");
                }
            }
            Ok(())
        }
        Err(e) => {
            let _ = revert(engine);
            Err(e)
        }
    }
}

fn revert(engine: &mut Engine) -> Result<()> {
    if engine.queued_preset.is_some() {
        finish(engine);
        engine.message = "Preset switch canceled. Your displays are unchanged.".into();
        return Ok(());
    }
    if let Some(previous) = engine.previous.take() {
        let _ = config::restore(&previous);
        finish(engine);
        engine.message = "Previous display layout restored.".into();
    }
    Ok(())
}

fn finish(engine: &mut Engine) {
    engine.previous = None;
    engine.selected = None;
    engine.pending_preset = None;
    engine.queued_preset = None;
    engine.pending_mode = None;
    engine.mode_device = None;
    engine.countdown.stop();
    engine.timer_deadline = None;
    if engine.wake_attempts > 0 {
        engine.timer_deadline = Some(Instant::now() + Duration::from_millis(2500));
    }
}

fn schedule_wake_restore(engine: &mut Engine) {
    engine.cached_modes.clear();
    engine.wake_attempts = 8;
    engine.stable_wake_checks = 0;
    if engine.previous.is_none() && engine.queued_preset.is_none() {
        engine.timer_deadline = Some(Instant::now() + Duration::from_millis(2500));
    }
    engine.message = "Wake restore scheduled.".into();
}

fn restore_wake(engine: &mut Engine) -> Result<bool> {
    let file = load_presets();
    if file.active.is_empty() {
        engine.wake_attempts = 0;
        return Ok(false);
    }
    let Some(preset) = file
        .presets
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(&file.active))
        .cloned()
    else {
        engine.wake_attempts = 0;
        return Ok(false);
    };
    let current = config::read(false)?;
    let connected = config::list(&current, false);
    let selected = match resolve_paths(&preset.paths, &connected) {
        Ok(selected) => selected,
        Err(_) => return Ok(false),
    };
    let active = current.active_targets();
    if selected == active {
        return Ok(false);
    }
    let snapshot = config::read(true)?;
    ensure!(
        !active.is_empty() && active == snapshot.active_targets(),
        "Windows is still restoring the connected displays."
    );
    match config::preview(&current, &selected) {
        Ok(()) => {
            let restored =
                config::wait_for_targets(&selected, Duration::from_millis(config::SETTLE_MS))?;
            ensure!(
                restored.active_targets() == selected,
                "Windows could not restore the complete preset."
            );
            config::save(&restored)?;
            Ok(true)
        }
        Err(e) => {
            let _ = config::restore(&snapshot);
            Err(e)
        }
    }
}

fn save_preset(engine: &mut Engine, name: &str, replace: bool) -> Result<()> {
    let name = validate_preset_name(name)?;
    let (_current, _) = config::read_settled(Duration::from_millis(config::SETTLE_MS))?;
    let connected = config::list(&config::read(false)?, true);
    let paths: Vec<String> = connected
        .iter()
        .filter(|m| m.active)
        .map(|m| m.device_path.clone())
        .collect();
    ensure!(
        !paths.is_empty(),
        "Enable at least one display before saving a preset."
    );
    resolve_paths(&paths, &connected)?;
    let mut file = load_presets();
    if let Some(existing) = file
        .presets
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(&name))
    {
        ensure!(replace, "A preset named \"{name}\" already exists.");
        file.presets[existing] = TopologyPreset {
            name: name.clone(),
            paths,
        };
    } else {
        file.presets.push(TopologyPreset {
            name: name.clone(),
            paths,
        });
    }
    file.active = name.clone();
    store_presets(&file)?;
    engine.message = "Preset saved.".into();
    Ok(())
}

fn set_active_preset(preset: Option<&TopologyPreset>) -> Result<()> {
    let mut file = load_presets();
    file.active = preset.map(|p| p.name.clone()).unwrap_or_default();
    store_presets(&file)
}

fn resolve_paths(paths: &[String], connected: &[config::Monitor]) -> Result<HashSet<DisplayId>> {
    ensure!(
        !paths.is_empty()
            && paths.iter().all(|p| !p.trim().is_empty())
            && paths
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect::<HashSet<_>>()
                .len()
                == paths.len(),
        "Choose unique connected displays."
    );
    let mut selected = HashSet::new();
    for path in paths {
        let matches: Vec<_> = connected
            .iter()
            .filter(|m| m.device_path.eq_ignore_ascii_case(path))
            .collect();
        ensure!(
            matches.len() == 1,
            "Windows could not identify every display in this preset. Reconnect the displays and try again."
        );
        selected.insert(matches[0].id);
    }
    Ok(selected)
}

fn retry<T>(mut action: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for attempt in 1..=3 {
        match action() {
            Ok(value) => return Ok(value),
            Err(e) => {
                let text = format!("{e:#}");
                let transient = text.to_ascii_lowercase().contains("updating the layout")
                    || text.contains("still updating the display layout")
                    || text.contains("activated a different set")
                    || text.contains("still restoring the connected displays");
                if attempt == 3 || !transient {
                    return Err(e);
                }
                last = Some(e);
                std::thread::sleep(Duration::from_millis(150 * attempt as u64));
            }
        }
    }
    Err(last.unwrap())
}

fn open_display_settings() -> Result<()> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("cmd")
        .args(["/C", "start", "ms-settings:display"])
        .creation_flags(crate::CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("Could not open display settings: {e}"))
}
