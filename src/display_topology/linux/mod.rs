//! Linux xrandr topology backend for Choose Monitor.

mod xrandr;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail, ensure};

use super::{
    Countdown, DisplayCommand, DisplayPosition, DisplayState, PendingChange, TopologyPreset,
    load_presets, store_presets, validate_preset_name,
};

struct Engine {
    countdown: Countdown,
    previous: Option<xrandr::Snapshot>,
    queued_preset: Option<TopologyPreset>,
    pending_preset: Option<TopologyPreset>,
    message: String,
    last_monitors: Vec<super::TopologyMonitor>,
    last_readable: bool,
}

impl Engine {
    fn new() -> Self {
        Self {
            countdown: Countdown::new(),
            previous: None,
            queued_preset: None,
            pending_preset: None,
            message: "Ready when you are.".into(),
            last_monitors: Vec::new(),
            last_readable: false,
        }
    }
}

fn engine() -> &'static Mutex<Engine> {
    static ENGINE: OnceLock<Mutex<Engine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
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
        if engine.countdown.remaining_secs() == 0
            && engine.countdown.active()
            && let Err(e) = apply_queued_preset(engine)
        {
            engine.message = format!("Could not switch preset: {e:#}");
        }
        return;
    }
    if engine.previous.is_none() {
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
        DisplayCommand::Refresh => snapshot(false, Some("Ready when you are.".into())),
        DisplayCommand::Identify => {
            let message = match xrandr::query() {
                Ok(snap) if snap.outputs.iter().any(|o| o.active) => {
                    "Identify highlights layout numbers in Choose Monitor.".into()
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
        DisplayCommand::RestoreWake => snapshot(
            false,
            Some("Wake restore is only available on a Windows Computer Link host.".into()),
        ),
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

fn snapshot(status_only: bool, message: Option<String>) -> Result<DisplayState> {
    if status_only {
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
    let file = load_presets();
    let (monitors, readable, read_error) = match xrandr::query() {
        Ok(snap) => (xrandr::to_topology(&snap.outputs), true, None::<String>),
        Err(e) => (Vec::new(), false, Some(format!("{e:#}"))),
    };
    let mut gate = lock_engine()?;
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
    let (monitors, readable) = match xrandr::query() {
        Ok(snap) => (xrandr::to_topology(&snap.outputs), true),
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

fn queue_preset(engine: &mut Engine, name: &str) -> Result<()> {
    let snap = xrandr::query()?;
    let file = load_presets();
    let preset = file
        .presets
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| anyhow::anyhow!("This preset no longer exists."))?;
    resolve_paths(&preset.paths, &snap)?;
    engine.queued_preset = Some(preset.clone());
    engine.countdown.start(true);
    engine.message = format!("Switching to {} in five seconds.", preset.name);
    Ok(())
}

fn apply_queued_preset(engine: &mut Engine) -> Result<()> {
    let preset = engine
        .queued_preset
        .take()
        .ok_or_else(|| anyhow::anyhow!("No queued preset."))?;
    engine.countdown.stop();
    match selection(engine, &preset.paths) {
        Ok(()) => {
            if engine.previous.is_none() {
                // Selection was already active.
                set_active_preset(Some(&preset))?;
                engine.message = format!("Preset active: {}", preset.name);
            } else {
                engine.pending_preset = Some(preset);
                // Keep immediately for presets after apply (Windows keeps after verify).
                keep(engine)?;
            }
            Ok(())
        }
        Err(e) => {
            finish(engine);
            Err(e)
        }
    }
}

fn selection(engine: &mut Engine, paths: &[String]) -> Result<()> {
    let before = xrandr::query()?;
    let want: Vec<String> = resolve_paths(paths, &before)?;
    let current_on = before.active_names();
    if want == current_on {
        engine.message = "This layout is already active.".into();
        return Ok(());
    }
    xrandr::apply_selection(&want)?;
    engine.previous = Some(before);
    begin(engine);
    Ok(())
}

fn arrange(engine: &mut Engine, positions: &[DisplayPosition]) -> Result<()> {
    let before = xrandr::query()?;
    let coords: Vec<(String, i32, i32)> = positions
        .iter()
        .map(|p| (p.path.clone(), p.x, p.y))
        .collect();
    // Skip no-op moves.
    let moved = coords.iter().any(|(path, x, y)| {
        before
            .outputs
            .iter()
            .find(|o| o.name == *path && o.active)
            .is_some_and(|o| o.x != *x || o.y != *y)
    });
    if !moved {
        engine.message = "Displays are already in that arrangement.".into();
        return Ok(());
    }
    xrandr::apply_positions(&coords)?;
    engine.previous = Some(before);
    begin(engine);
    Ok(())
}

fn set_mode(
    engine: &mut Engine,
    path: &str,
    width: u32,
    height: u32,
    hz: u32,
    interlaced: bool,
) -> Result<()> {
    let before = xrandr::query()?;
    let output = before
        .outputs
        .iter()
        .find(|o| o.name == path && o.active)
        .ok_or_else(|| anyhow::anyhow!("This display is no longer active."))?;
    if output.width == width && output.height == height && output.hz == hz {
        // Interlaced rare; treat matching WxH@Hz as already current.
        let _ = interlaced;
        engine.message = "That mode is already active.".into();
        return Ok(());
    }
    xrandr::apply_mode(path, width, height, hz, interlaced)?;
    engine.previous = Some(before);
    begin(engine);
    Ok(())
}

fn begin(engine: &mut Engine) {
    engine.countdown.start(false);
    engine.message = "Check your displays, then keep the change.".into();
}

fn keep(engine: &mut Engine) -> Result<()> {
    if engine.previous.is_none() {
        return Ok(());
    }
    let preset = engine.pending_preset.clone();
    finish(engine);
    engine.message = if let Some(preset) = &preset {
        if let Err(e) = set_active_preset(Some(preset)) {
            format!("Layout saved, but the active preset could not be updated: {e:#}")
        } else {
            format!("Preset active: {}", preset.name)
        }
    } else {
        "Display changes saved.".into()
    };
    Ok(())
}

fn revert(engine: &mut Engine) -> Result<()> {
    if engine.queued_preset.is_some() {
        finish(engine);
        engine.message = "Preset switch canceled. Your displays are unchanged.".into();
        return Ok(());
    }
    if let Some(previous) = engine.previous.take() {
        let _ = xrandr::restore(&previous);
        finish(engine);
        engine.message = "Previous display layout restored.".into();
    }
    Ok(())
}

fn finish(engine: &mut Engine) {
    engine.previous = None;
    engine.pending_preset = None;
    engine.queued_preset = None;
    engine.countdown.stop();
}

fn save_preset(engine: &mut Engine, name: &str, replace: bool) -> Result<()> {
    let name = validate_preset_name(name)?;
    let snap = xrandr::query()?;
    let paths = snap.active_names();
    ensure!(
        !paths.is_empty(),
        "Enable at least one display before saving a preset."
    );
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
    engine.message = format!("Saved preset \"{name}\".");
    Ok(())
}

fn set_active_preset(preset: Option<&TopologyPreset>) -> Result<()> {
    let mut file = load_presets();
    file.active = preset.map(|p| p.name.clone()).unwrap_or_default();
    store_presets(&file)
}

fn resolve_paths(paths: &[String], snap: &xrandr::Snapshot) -> Result<Vec<String>> {
    ensure!(!paths.is_empty(), "Enable at least one display.");
    let mut resolved = Vec::new();
    for path in paths {
        let found = snap
            .outputs
            .iter()
            .find(|o| o.connected && o.name.eq_ignore_ascii_case(path))
            .ok_or_else(|| anyhow::anyhow!("Display {path} is not connected."))?;
        if !resolved.iter().any(|n: &String| n == &found.name) {
            resolved.push(found.name.clone());
        }
    }
    Ok(resolved)
}

fn open_display_settings() -> Result<()> {
    for cmd in [
        &["gnome-control-center", "display"][..],
        &["systemsettings", "kcm_kscreen"][..],
        &["systemsettings5", "kcm_kscreen"][..],
        &["xfce4-display-settings"][..],
        &["mate-display-properties"][..],
        &["xdg-open", "gnome-control-center://display"][..],
    ] {
        if std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("Could not open a display settings app on this Linux desktop.")
}
