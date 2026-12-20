//! Auto-hiding floating buttons for uncaptured fullscreen sessions.
//!
//! When the session window is fullscreen and the mouse is not captured (e.g.
//! Work mode fullscreen, or Game mode after releasing capture with Ctrl+Alt+G),
//! moving the mouse reveals a floating bar at the top center of the window:
//! an "Exit fullscreen" button and, in sessions that send input, a "Send
//! Alt+Tab" switch that shows and changes whether Alt+Tab and the Windows key
//! go to the other computer (the same as Ctrl+Alt+K). The bar stays hidden
//! while mouse capture is active so gaming input is never interrupted, and
//! auto-hides after a brief period of pointer inactivity.

use std::time::{Duration, Instant};

use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton};
use winit::window::Window;

/// How long the bar stays visible after the last mouse move.
pub(super) const AUTO_HIDE_DELAY: Duration = Duration::from_millis(2500);

const TOP_MARGIN_LOGICAL: f64 = 14.0;
const BUTTON_WIDTH_LOGICAL: f64 = 152.0;
const KEYS_BUTTON_WIDTH_LOGICAL: f64 = 140.0;
const BUTTON_GAP_LOGICAL: f64 = 8.0;
const BUTTON_HEIGHT_LOGICAL: f64 = 34.0;
const CORNER_RADIUS_LOGICAL: f64 = 17.0;
const LABEL: &str = "Exit fullscreen";
const KEYS_LABEL: &str = "Send Alt+Tab";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn contains(self, pos: PhysicalPosition<f64>) -> bool {
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        let x1 = x0 + f64::from(self.width);
        let y1 = y0 + f64::from(self.height);
        pos.x >= x0 && pos.x < x1 && pos.y >= y0 && pos.y < y1
    }
}

/// A button on the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BarButton {
    ExitFullscreen,
    /// The "Send Alt+Tab" switch.
    SystemKeys,
}

/// Where the bar and its buttons sit in the window, in window pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub bar: Rect,
    pub exit: Rect,
    pub keys: Option<Rect>,
}

impl Layout {
    fn button_at(&self, pos: PhysicalPosition<f64>) -> Option<BarButton> {
        if self.exit.contains(pos) {
            Some(BarButton::ExitFullscreen)
        } else if self.keys.is_some_and(|keys| keys.contains(pos)) {
            Some(BarButton::SystemKeys)
        } else {
            None
        }
    }
}

/// Lays the bar out at the top center of the window. The Alt+Tab switch is
/// left out when asked, or when the window is too narrow for both buttons.
pub(super) fn layout(
    window_size: PhysicalSize<u32>,
    scale_factor: f64,
    with_keys: bool,
) -> Option<Layout> {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let px = |logical: f64| (logical * scale).round().max(1.0) as u32;
    let exit_width = px(BUTTON_WIDTH_LOGICAL);
    let (keys_width, gap) = if with_keys {
        (px(KEYS_BUTTON_WIDTH_LOGICAL), px(BUTTON_GAP_LOGICAL))
    } else {
        (0, 0)
    };
    let width = exit_width + gap + keys_width;
    let height = px(BUTTON_HEIGHT_LOGICAL);
    let top_margin = (TOP_MARGIN_LOGICAL * scale).round().max(0.0) as u32;
    let pad = (8.0 * scale).round().max(4.0) as u32;

    if window_size.width < width.saturating_add(pad * 2)
        || window_size.height < height.saturating_add(top_margin).saturating_add(pad)
    {
        return if with_keys {
            layout(window_size, scale_factor, false)
        } else {
            None
        };
    }

    let x = ((window_size.width - width) / 2) as i32;
    let y = top_margin as i32;
    Some(Layout {
        bar: Rect {
            x,
            y,
            width,
            height,
        },
        exit: Rect {
            x,
            y,
            width: exit_width,
            height,
        },
        keys: with_keys.then(|| Rect {
            x: x + (exit_width + gap) as i32,
            y,
            width: keys_width,
            height,
        }),
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CursorMoveOutcome {
    /// Overlay visibility or hover visual state changed and needs a repaint/sync.
    pub visual_changed: bool,
    /// Whether the pointer entered or left a button (for cursor icon updates).
    pub hover_changed: bool,
    /// True while the pointer is interacting with a button so the remote host
    /// does not receive cursor movement behind it.
    pub consume: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MouseInputOutcome {
    /// True when a button consumed this click event.
    pub consume: bool,
    /// True when a completed click on "Exit fullscreen" should exit fullscreen.
    pub exit_fullscreen: bool,
    /// True when a completed click on "Send Alt+Tab" should switch it.
    pub toggle_system_keys: bool,
    /// True when the bar's visual state changed.
    pub visual_changed: bool,
}

pub(super) use platform::OverlaySurface;

/// Platform-independent state machine for the floating fullscreen bar.
#[derive(Debug)]
pub(super) struct BarState {
    fullscreen: bool,
    captured: bool,
    focused: bool,
    visible: bool,
    hovered: Option<BarButton>,
    pressed: Option<BarButton>,
    hide_at: Option<Instant>,
    window_size: PhysicalSize<u32>,
    layout: Option<Layout>,
    scale_factor: f64,
    /// Whether the "Send Alt+Tab" switch is on, or `None` to leave it out.
    system_keys: Option<bool>,
}

impl BarState {
    pub(super) fn new() -> Self {
        Self {
            fullscreen: false,
            captured: false,
            focused: false,
            visible: false,
            hovered: None,
            pressed: None,
            hide_at: None,
            window_size: PhysicalSize::new(0, 0),
            layout: None,
            scale_factor: 1.0,
            system_keys: None,
        }
    }

    pub(super) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(super) fn is_hovered(&self) -> bool {
        self.hovered_button().is_some()
    }

    pub(super) fn hovered_button(&self) -> Option<BarButton> {
        self.hovered.filter(|_| self.visible)
    }

    pub(super) fn pressed_button(&self) -> Option<BarButton> {
        self.pressed.filter(|_| self.visible)
    }

    #[cfg(test)]
    pub(super) fn is_pressed(&self) -> bool {
        self.pressed_button().is_some()
    }

    pub(super) fn layout(&self) -> Option<Layout> {
        self.layout
    }

    #[cfg(test)]
    pub(super) fn rect(&self) -> Option<Rect> {
        self.layout.map(|l| l.bar)
    }

    pub(super) fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    pub(super) fn system_keys(&self) -> Option<bool> {
        self.system_keys
    }

    /// Next auto-hide deadline, if the bar is currently counting down.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        (self.visible && self.hovered.is_none() && self.pressed.is_none())
            .then_some(self.hide_at)
            .flatten()
    }

    fn can_show(&self) -> bool {
        self.fullscreen && !self.captured && self.focused && self.layout.is_some()
    }

    fn hide_now(&mut self) -> bool {
        let changed = self.visible || self.hovered.is_some() || self.pressed.is_some();
        self.visible = false;
        self.hovered = None;
        self.pressed = None;
        self.hide_at = None;
        changed
    }

    /// Recomputes the layout. Returns whether a visible bar needs redrawing.
    fn relayout(&mut self) -> bool {
        let prev = self.layout;
        self.layout = layout(
            self.window_size,
            self.scale_factor,
            self.system_keys.is_some(),
        );
        if self.layout.is_none() {
            return self.hide_now();
        }
        if self.layout.is_some_and(|l| l.keys.is_none())
            && self.hovered == Some(BarButton::SystemKeys)
        {
            self.hovered = None;
        }
        self.visible && prev != self.layout
    }

    pub(super) fn set_layout(&mut self, window_size: PhysicalSize<u32>, scale_factor: f64) -> bool {
        let prev_scale = self.scale_factor;
        self.window_size = window_size;
        self.scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let moved = self.relayout();
        moved || (self.visible && (prev_scale - self.scale_factor).abs() > 1e-3)
    }

    /// Shows the "Send Alt+Tab" switch as on or off, or leaves it out with
    /// `None`. Returns whether a visible bar needs redrawing.
    pub(super) fn set_system_keys(&mut self, on: Option<bool>) -> bool {
        if self.system_keys == on {
            return false;
        }
        let reshaped = self.system_keys.is_some() != on.is_some();
        self.system_keys = on;
        if reshaped {
            self.relayout();
        }
        self.visible
    }

    pub(super) fn set_fullscreen(&mut self, fullscreen: bool, now: Instant) -> bool {
        self.fullscreen = fullscreen;
        if !fullscreen {
            return self.hide_now();
        }
        if self.can_show() {
            let was_visible = self.visible;
            self.visible = true;
            self.hide_at = Some(now + AUTO_HIDE_DELAY);
            !was_visible
        } else {
            self.hide_now()
        }
    }

    pub(super) fn set_captured(&mut self, captured: bool) -> bool {
        self.captured = captured;
        if captured { self.hide_now() } else { false }
    }

    pub(super) fn set_focused(&mut self, focused: bool) -> bool {
        self.focused = focused;
        if !focused { self.hide_now() } else { false }
    }

    pub(super) fn on_cursor_moved(
        &mut self,
        pos: PhysicalPosition<f64>,
        now: Instant,
    ) -> CursorMoveOutcome {
        let prev_visible = self.visible;
        let prev_hovered = self.hovered_button();
        if !self.can_show() {
            let changed = self.hide_now();
            return CursorMoveOutcome {
                visual_changed: changed,
                hover_changed: prev_hovered.is_some(),
                consume: false,
            };
        }
        let Some(layout) = self.layout else {
            return CursorMoveOutcome::default();
        };

        self.visible = true;
        let hit = layout.button_at(pos);
        self.hovered = hit;
        if hit.is_some() || self.pressed.is_some() {
            self.hide_at = None;
        } else {
            self.hide_at = Some(now + AUTO_HIDE_DELAY);
        }

        let now_hovered = self.hovered_button();
        CursorMoveOutcome {
            visual_changed: !prev_visible || prev_hovered != now_hovered,
            hover_changed: prev_hovered.is_some() != now_hovered.is_some(),
            consume: hit.is_some() || self.pressed.is_some(),
        }
    }

    pub(super) fn on_cursor_left(&mut self) -> (bool, bool) {
        let prev_hovered = self.is_hovered();
        let changed = self.hide_now();
        (changed, prev_hovered)
    }

    pub(super) fn on_mouse_input(
        &mut self,
        button: MouseButton,
        state: ElementState,
        now: Instant,
    ) -> MouseInputOutcome {
        if button != MouseButton::Left {
            return MouseInputOutcome::default();
        }
        match state {
            ElementState::Pressed => match self.hovered_button() {
                Some(target) => {
                    self.pressed = Some(target);
                    self.hide_at = None;
                    MouseInputOutcome {
                        consume: true,
                        visual_changed: true,
                        ..MouseInputOutcome::default()
                    }
                }
                None => MouseInputOutcome::default(),
            },
            ElementState::Released => {
                let Some(pressed) = self.pressed.take() else {
                    return MouseInputOutcome::default();
                };
                let trigger = self.visible && self.hovered == Some(pressed);
                let mut out = MouseInputOutcome {
                    consume: true,
                    visual_changed: true,
                    ..MouseInputOutcome::default()
                };
                match (trigger, pressed) {
                    (true, BarButton::ExitFullscreen) => {
                        self.hide_now();
                        out.exit_fullscreen = true;
                    }
                    // The bar stays up so the switch's new state shows.
                    (true, BarButton::SystemKeys) => out.toggle_system_keys = true,
                    (false, _) => {
                        if self.visible && self.hovered.is_none() {
                            self.hide_at = Some(now + AUTO_HIDE_DELAY);
                        }
                    }
                }
                out
            }
        }
    }

    pub(super) fn poll_timeout(&mut self, now: Instant) -> bool {
        if self.visible
            && self.hovered.is_none()
            && self.pressed.is_none()
            && self.hide_at.is_some_and(|deadline| now >= deadline)
        {
            self.hide_now()
        } else {
            false
        }
    }
}

/// Manages both the state machine and the native floating overlay window.
pub(super) struct FullscreenBar {
    state: BarState,
    surface: Option<platform::OverlaySurface>,
}

impl FullscreenBar {
    pub(super) fn new() -> Self {
        Self {
            state: BarState::new(),
            surface: None,
        }
    }

    pub(super) fn attach(&mut self, window: &Window) {
        self.state
            .set_layout(window.inner_size(), window.scale_factor());
        match platform::OverlaySurface::new(window) {
            Ok(surface) => self.surface = Some(surface),
            Err(e) => {
                log::debug!("could not create fullscreen exit overlay: {e:#}");
                self.surface = None;
            }
        }
        self.sync();
    }

    pub(super) fn detach(&mut self) {
        self.state.hide_now();
        self.surface = None;
    }

    pub(super) fn is_hovered(&self) -> bool {
        self.state.is_hovered()
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.state.next_deadline()
    }

    pub(super) fn set_layout(&mut self, window: &Window) {
        if self
            .state
            .set_layout(window.inner_size(), window.scale_factor())
        {
            self.sync();
        }
    }

    /// Shows the "Send Alt+Tab" switch as on or off, or leaves it out.
    pub(super) fn set_system_keys(&mut self, on: Option<bool>) {
        if self.state.set_system_keys(on) {
            self.sync();
        }
    }

    pub(super) fn set_fullscreen(&mut self, fullscreen: bool, now: Instant) {
        if self.state.set_fullscreen(fullscreen, now) {
            self.sync();
        }
    }

    pub(super) fn set_captured(&mut self, captured: bool) -> bool {
        let prev_hovered = self.state.is_hovered();
        if self.state.set_captured(captured) {
            self.sync();
        }
        prev_hovered != self.state.is_hovered()
    }

    pub(super) fn set_focused(&mut self, focused: bool) -> bool {
        let prev_hovered = self.state.is_hovered();
        if self.state.set_focused(focused) {
            self.sync();
        }
        prev_hovered != self.state.is_hovered()
    }

    pub(super) fn on_cursor_moved(
        &mut self,
        pos: PhysicalPosition<f64>,
        now: Instant,
    ) -> CursorMoveOutcome {
        let out = self.state.on_cursor_moved(pos, now);
        if out.visual_changed {
            self.sync();
        }
        out
    }

    pub(super) fn on_cursor_left(&mut self) -> bool {
        let (changed, hover_changed) = self.state.on_cursor_left();
        if changed {
            self.sync();
        }
        hover_changed
    }

    pub(super) fn on_mouse_input(
        &mut self,
        button: MouseButton,
        state: ElementState,
        now: Instant,
    ) -> MouseInputOutcome {
        let out = self.state.on_mouse_input(button, state, now);
        if out.visual_changed {
            self.sync();
        }
        out
    }

    pub(super) fn poll_timeout(&mut self, now: Instant) {
        if self.state.poll_timeout(now) {
            self.sync();
        }
    }

    pub(super) fn raise(&mut self) {
        if self.state.is_visible()
            && let Some(surface) = self.surface.as_mut()
            && let Err(e) = surface.raise()
        {
            log::debug!("could not raise fullscreen exit overlay: {e:#}");
        }
    }

    fn sync(&mut self) {
        let Some(surface) = &mut self.surface else {
            return;
        };
        if !self.state.is_visible() {
            if let Err(e) = surface.hide() {
                log::debug!("could not hide fullscreen exit overlay: {e:#}");
            }
            return;
        }
        let Some(layout) = self.state.layout() else {
            return;
        };
        let rgba = render_bar_rgba(
            &layout,
            self.state.scale_factor(),
            self.state.hovered_button(),
            self.state.pressed_button(),
            self.state.system_keys().unwrap_or(false),
        );
        if let Err(e) = surface.show(layout.bar, &rgba, self.state.scale_factor()) {
            log::debug!("could not show fullscreen exit overlay: {e:#}");
        }
    }
}

/// Renders the whole bar: each button's pill on a transparent background.
fn render_bar_rgba(
    layout: &Layout,
    scale_factor: f64,
    hovered: Option<BarButton>,
    pressed: Option<BarButton>,
    system_keys: bool,
) -> Vec<u8> {
    let w = layout.bar.width as usize;
    let h = layout.bar.height as usize;
    let mut buf = vec![0u8; w * h * 4];
    let mut blit = |rect: Rect, pill: &[u8]| {
        let x0 = usize::try_from(rect.x - layout.bar.x).unwrap_or(0);
        let pw = rect.width as usize;
        if pill.len() != pw * h * 4 || x0 + pw > w {
            return;
        }
        for y in 0..h {
            let src = &pill[y * pw * 4..(y + 1) * pw * 4];
            buf[(y * w + x0) * 4..(y * w + x0 + pw) * 4].copy_from_slice(src);
        }
    };
    let state = |button| (hovered == Some(button), pressed == Some(button));

    let (hov, prs) = state(BarButton::ExitFullscreen);
    blit(
        layout.exit,
        &render_pill_rgba(
            layout.exit.width,
            layout.exit.height,
            scale_factor,
            hov,
            prs,
            false,
            Icon::Exit,
            LABEL,
        ),
    );
    if let Some(keys) = layout.keys {
        let (hov, prs) = state(BarButton::SystemKeys);
        blit(
            keys,
            &render_pill_rgba(
                keys.width,
                keys.height,
                scale_factor,
                hov,
                prs,
                system_keys,
                Icon::Check(system_keys),
                KEYS_LABEL,
            ),
        );
    }
    buf
}

#[derive(Clone, Copy)]
enum Icon {
    Exit,
    /// A checkbox, ticked when on.
    Check(bool),
}

/// Renders the "Exit fullscreen" pill on its own.
#[cfg(test)]
fn render_button_rgba(
    width: u32,
    height: u32,
    scale_factor: f64,
    hovered: bool,
    pressed: bool,
) -> Vec<u8> {
    render_pill_rgba(
        width,
        height,
        scale_factor,
        hovered,
        pressed,
        false,
        Icon::Exit,
        LABEL,
    )
}

/// Renders an anti-aliased straight-RGBA pill button with an icon and label,
/// tinted blue while `on`.
#[allow(clippy::too_many_arguments)]
fn render_pill_rgba(
    width: u32,
    height: u32,
    scale_factor: f64,
    hovered: bool,
    pressed: bool,
    on: bool,
    icon: Icon,
    label: &str,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Vec::new();
    }

    let bg: [f32; 4] = match (on, pressed, hovered) {
        (true, true, _) => [48.0, 108.0, 205.0, 248.0],
        (true, false, true) => [38.0, 94.0, 188.0, 240.0],
        (true, false, false) => [28.0, 78.0, 160.0, 230.0],
        (false, true, _) => [58.0, 64.0, 78.0, 248.0],
        (false, false, true) => [40.0, 45.0, 56.0, 240.0],
        (false, false, false) => [20.0, 22.0, 27.0, 224.0],
    };
    let border: [f32; 4] = if hovered || pressed {
        [255.0, 255.0, 255.0, 128.0]
    } else {
        [255.0, 255.0, 255.0, 64.0]
    };

    let hh = height as f32 * 0.5;
    let radius = ((CORNER_RADIUS_LOGICAL * scale_factor) as f32).min(hh - 0.5);
    let border_w = (scale_factor as f32).clamp(1.0, 2.0);
    let mut buf = super::stats_hud::render_rounded_rect_rgba(w, h, radius, border_w, bg, border);

    let glyph_scale = ((height as f64) / 28.0).round().max(1.0) as usize;
    let glyph_w = 5 * glyph_scale;
    let glyph_h = 7 * glyph_scale;
    let glyph_gap = glyph_scale;
    let chars = label.chars().count();
    let text_w = chars * glyph_w + chars.saturating_sub(1) * glyph_gap;
    let icon_size = 9 * glyph_scale;
    let icon_gap = 6 * glyph_scale;
    let total_w = icon_size + icon_gap + text_w;
    let start_x = w.saturating_sub(total_w) / 2;
    let text_y = h.saturating_sub(glyph_h) / 2;
    let icon_y = h.saturating_sub(icon_size) / 2;

    let fg = [245u8, 247, 250, 255];
    let mut canvas = Canvas {
        buf: &mut buf,
        w,
        h,
    };
    match icon {
        Icon::Exit => canvas.draw_icon(&EXIT_ICON, start_x, icon_y, glyph_scale, fg),
        Icon::Check(true) => canvas.draw_icon(&CHECKED_ICON, start_x, icon_y, glyph_scale, fg),
        Icon::Check(false) => canvas.draw_icon(&UNCHECKED_ICON, start_x, icon_y, glyph_scale, fg),
    }

    let mut cursor_x = start_x + icon_size + icon_gap;
    for ch in label.chars() {
        canvas.draw_glyph(cursor_x, text_y, glyph_scale, ch, fg);
        cursor_x += glyph_w + glyph_gap;
    }

    buf
}

/// A 9x9 inward-corners "exit fullscreen" glyph.
#[rustfmt::skip]
const EXIT_ICON: [u16; 9] = [
    0b001000100,
    0b001000100,
    0b111000111,
    0b000000000,
    0b000000000,
    0b000000000,
    0b111000111,
    0b001000100,
    0b001000100,
];

/// A 9x9 empty checkbox.
#[rustfmt::skip]
const UNCHECKED_ICON: [u16; 9] = [
    0b111111111,
    0b100000001,
    0b100000001,
    0b100000001,
    0b100000001,
    0b100000001,
    0b100000001,
    0b100000001,
    0b111111111,
];

/// A 9x9 ticked checkbox.
#[rustfmt::skip]
const CHECKED_ICON: [u16; 9] = [
    0b111111111,
    0b100000001,
    0b100000001,
    0b100000011,
    0b101000101,
    0b100101001,
    0b100010001,
    0b100000001,
    0b111111111,
];

struct Canvas<'a> {
    buf: &'a mut [u8],
    w: usize,
    h: usize,
}

impl Canvas<'_> {
    fn blend_pixel(&mut self, x: usize, y: usize, fg: [u8; 4]) {
        if x >= self.w || y >= self.h {
            return;
        }
        let idx = (y * self.w + x) * 4;
        let a = f32::from(fg[3]) / 255.0;
        let inv = 1.0 - a;
        self.buf[idx] = (f32::from(self.buf[idx]) * inv + f32::from(fg[0]) * a).round() as u8;
        self.buf[idx + 1] =
            (f32::from(self.buf[idx + 1]) * inv + f32::from(fg[1]) * a).round() as u8;
        self.buf[idx + 2] =
            (f32::from(self.buf[idx + 2]) * inv + f32::from(fg[2]) * a).round() as u8;
        self.buf[idx + 3] = self.buf[idx + 3].max(fg[3]);
    }

    /// Draws a 9x9 bitmap icon scaled by `scale`.
    fn draw_icon(&mut self, icon: &[u16; 9], x0: usize, y0: usize, scale: usize, fg: [u8; 4]) {
        for (row, &bits) in icon.iter().enumerate() {
            for col in 0..9 {
                if (bits >> (8 - col)) & 1 != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            self.blend_pixel(x0 + col * scale + sx, y0 + row * scale + sy, fg);
                        }
                    }
                }
            }
        }
    }

    fn draw_glyph(&mut self, x0: usize, y0: usize, scale: usize, ch: char, fg: [u8; 4]) {
        let rows = glyph_5x7(ch);
        for (row, &bits) in rows.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            self.blend_pixel(x0 + col * scale + sx, y0 + row * scale + sy, fg);
                        }
                    }
                }
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'x' => [
            0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001,
        ],
        'i' => [
            0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        't' => [
            0b00100, 0b00100, 0b11110, 0b00100, 0b00100, 0b00101, 0b00010,
        ],
        'f' => [
            0b00110, 0b01001, 0b01000, 0b11110, 0b01000, 0b01000, 0b01000,
        ],
        'u' => [
            0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101,
        ],
        'l' => [
            0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        's' => [
            0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110,
        ],
        'c' => [
            0b00000, 0b00000, 0b01110, 0b10001, 0b10000, 0b10001, 0b01110,
        ],
        'r' => [
            0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000,
        ],
        'e' => [
            0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110,
        ],
        'n' => [
            0b00000, 0b00000, 0b10110, 0b11001, 0b10001, 0b10001, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'a' => [
            0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111,
        ],
        'b' => [
            0b10000, 0b10000, 0b10110, 0b11001, 0b10001, 0b10001, 0b11110,
        ],
        'd' => [
            0b00001, 0b00001, 0b01101, 0b10011, 0b10001, 0b10001, 0b01111,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        _ => [0; 7],
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use anyhow::{Context, Result, bail};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::SK;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
        CreateWindowAux, ImageFormat, Rectangle, StackMode, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;

    use super::Rect;

    pub(in crate::client) struct OverlaySurface {
        conn: RustConnection,
        window: u32,
        gc: u32,
        depth: u8,
        visible: bool,
    }

    impl OverlaySurface {
        pub(in crate::client) fn new(parent_window: &Window) -> Result<Self> {
            let parent = match parent_window.window_handle()?.as_raw() {
                RawWindowHandle::Xlib(h) => u32::try_from(h.window)?,
                RawWindowHandle::Xcb(h) => h.window.get(),
                _ => bail!("fullscreen overlay requires an X11 window"),
            };
            let (conn, _) = x11rb::connect(None)?;
            conn.xfixes_query_version(4, 0)?.reply()?;
            let root = conn.get_geometry(parent)?.reply()?.root;
            let screen = conn
                .setup()
                .roots
                .iter()
                .find(|s| s.root == root)
                .context("viewer window has no X11 screen")?;
            let depth = screen.root_depth;
            if depth != 24 && depth != 32 {
                bail!("unsupported X11 color depth {depth} for fullscreen overlay");
            }
            let window = conn.generate_id()?;
            conn.create_window(
                depth,
                window,
                parent,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new().colormap(screen.default_colormap),
            )?
            .check()?;

            // Input-transparent so all mouse moves and clicks go to the main winit window.
            let empty = conn.generate_id()?;
            conn.xfixes_create_region(empty, &[])?.check()?;
            conn.xfixes_set_window_shape_region(window, SK::INPUT, 0, 0, empty)?
                .check()?;
            conn.xfixes_destroy_region(empty)?;

            let gc = conn.generate_id()?;
            conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;

            Ok(Self {
                conn,
                window,
                gc,
                depth,
                visible: false,
            })
        }

        pub(in crate::client) fn show(
            &mut self,
            rect: Rect,
            rgba: &[u8],
            _scale_factor: f64,
        ) -> Result<()> {
            let width = u16::try_from(rect.width)?;
            let height = u16::try_from(rect.height)?;

            let mut bgrx = Vec::with_capacity(rgba.len());
            for px in rgba.as_chunks::<4>().0 {
                let a = u16::from(px[3]);
                let bg = [20u16, 22, 27];
                let r = ((u16::from(px[0]) * a + bg[0] * (255 - a)) / 255) as u8;
                let g = ((u16::from(px[1]) * a + bg[1] * (255 - a)) / 255) as u8;
                let b = ((u16::from(px[2]) * a + bg[2] * (255 - a)) / 255) as u8;
                bgrx.extend_from_slice(&[b, g, r, 0xff]);
            }

            let pixmap = self.conn.generate_id()?;
            self.conn
                .create_pixmap(self.depth, pixmap, self.window, width, height)?;
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                self.gc,
                width,
                height,
                0,
                0,
                0,
                self.depth,
                &bgrx,
            )?;

            // Clip the X11 child window to the pills' silhouettes for rounded
            // corners and the gap between buttons.
            let mut rects = Vec::with_capacity(height as usize);
            for y in 0..usize::from(height) {
                let row = &rgba[y * usize::from(width) * 4..(y + 1) * usize::from(width) * 4];
                let pixels = row.as_chunks::<4>().0;
                let mut x = 0;
                while x < pixels.len() {
                    if pixels[x][3] < 96 {
                        x += 1;
                        continue;
                    }
                    let start = x;
                    while x < pixels.len() && pixels[x][3] >= 96 {
                        x += 1;
                    }
                    rects.push(Rectangle {
                        x: start as i16,
                        y: y as i16,
                        width: (x - start) as u16,
                        height: 1,
                    });
                }
            }
            let shape = self.conn.generate_id()?;
            self.conn.xfixes_create_region(shape, &rects)?;
            self.conn
                .xfixes_set_window_shape_region(self.window, SK::BOUNDING, 0, 0, shape)?;
            self.conn.xfixes_destroy_region(shape)?;

            self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x(rect.x)
                    .y(rect.y)
                    .width(rect.width)
                    .height(rect.height)
                    .stack_mode(StackMode::ABOVE),
            )?;
            self.conn.change_window_attributes(
                self.window,
                &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
            )?;
            self.conn.free_pixmap(pixmap)?;
            self.conn.clear_area(false, self.window, 0, 0, 0, 0)?;
            if !self.visible {
                self.conn.map_window(self.window)?;
                self.visible = true;
            }
            self.conn.flush()?;
            Ok(())
        }

        pub(in crate::client) fn raise(&mut self) -> Result<()> {
            if self.visible {
                self.conn.configure_window(
                    self.window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )?;
                self.conn.flush()?;
            }
            Ok(())
        }

        pub(in crate::client) fn hide(&mut self) -> Result<()> {
            if self.visible {
                self.conn.unmap_window(self.window)?;
                self.conn.flush()?;
                self.visible = false;
            }
            Ok(())
        }
    }

    impl Drop for OverlaySurface {
        fn drop(&mut self) {
            let _ = self.conn.free_gc(self.gc);
            let _ = self.conn.destroy_window(self.window);
            let _ = self.conn.flush();
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ptr::{null, null_mut};
    use std::sync::Once;

    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{HWND, POINT, SIZE};
    use windows_sys::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        ClientToScreen, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDC, ReleaseDC, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOP, RegisterClassW, SW_HIDE,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
        ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::Rect;

    const CLASS_NAME: &[u16] = &[
        b'C' as u16,
        b'L' as u16,
        b'F' as u16,
        b's' as u16,
        b'B' as u16,
        b'a' as u16,
        b'r' as u16,
        0,
    ];

    pub(in crate::client) struct OverlaySurface {
        owner: HWND,
        hwnd: HWND,
        visible: bool,
    }

    impl OverlaySurface {
        pub(in crate::client) fn new(parent_window: &Window) -> Result<Self> {
            let owner = match parent_window.window_handle()?.as_raw() {
                RawWindowHandle::Win32(h) => h.hwnd.get() as HWND,
                _ => bail!("fullscreen overlay requires a Win32 window"),
            };

            static REGISTER: Once = Once::new();
            REGISTER.call_once(|| {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(DefWindowProcW),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: null_mut(),
                    hIcon: null_mut(),
                    hCursor: null_mut(),
                    hbrBackground: null_mut(),
                    lpszMenuName: null(),
                    lpszClassName: CLASS_NAME.as_ptr(),
                };
                // SAFETY: static window class registration with DefWindowProcW.
                unsafe {
                    RegisterClassW(&wc);
                }
            });

            // Owned layered transparent popup floats over Direct3D/OpenGL video
            // without stealing focus or intercepting mouse input.
            // SAFETY: valid class name and owner HWND on the UI thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    CLASS_NAME.as_ptr(),
                    null(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    owner,
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            if hwnd.is_null() {
                bail!("CreateWindowExW failed for fullscreen overlay");
            }
            Ok(Self {
                owner,
                hwnd,
                visible: false,
            })
        }

        pub(in crate::client) fn show(
            &mut self,
            rect: Rect,
            rgba: &[u8],
            _scale_factor: f64,
        ) -> Result<()> {
            let mut origin = POINT {
                x: rect.x,
                y: rect.y,
            };
            // SAFETY: owner is the live session HWND.
            unsafe {
                if ClientToScreen(self.owner, &mut origin) == 0 {
                    bail!("ClientToScreen failed for fullscreen overlay");
                }
            }

            let width = rect.width as i32;
            let height = rect.height as i32;
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [Default::default()],
            };

            // SAFETY: GDI resources are paired with ReleaseDC / DeleteObject / DeleteDC.
            unsafe {
                let screen_dc = GetDC(null_mut());
                if screen_dc.is_null() {
                    bail!("GetDC failed");
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    ReleaseDC(null_mut(), screen_dc);
                    bail!("CreateCompatibleDC failed");
                }
                let mut bits: *mut core::ffi::c_void = null_mut();
                let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                if dib.is_null() || bits.is_null() {
                    DeleteDC(mem_dc);
                    ReleaseDC(null_mut(), screen_dc);
                    bail!("CreateDIBSection failed");
                }
                let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), rgba.len());
                for (src, out) in rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    let a = u16::from(src[3]);
                    out[0] = ((u16::from(src[2]) * a) / 255) as u8;
                    out[1] = ((u16::from(src[1]) * a) / 255) as u8;
                    out[2] = ((u16::from(src[0]) * a) / 255) as u8;
                    out[3] = src[3];
                }

                let old = SelectObject(mem_dc, dib);
                let size = SIZE {
                    cx: width,
                    cy: height,
                };
                let src_pt = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let ok = UpdateLayeredWindow(
                    self.hwnd, screen_dc, &origin, &size, mem_dc, &src_pt, 0, &blend, ULW_ALPHA,
                );
                SelectObject(mem_dc, old);
                DeleteObject(dib);
                DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                if ok == 0 {
                    bail!("UpdateLayeredWindow failed");
                }
                if !self.visible {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    self.visible = true;
                }
                SetWindowPos(
                    self.hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
            Ok(())
        }

        pub(in crate::client) fn raise(&mut self) -> Result<()> {
            if self.visible {
                // SAFETY: hwnd is owned by this struct.
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOP,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
            Ok(())
        }

        pub(in crate::client) fn hide(&mut self) -> Result<()> {
            if self.visible {
                // SAFETY: hwnd is owned by this struct.
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
            Ok(())
        }
    }

    impl Drop for OverlaySurface {
        fn drop(&mut self) {
            // SAFETY: hwnd is owned by this struct and dropped on the UI thread.
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ptr::null_mut;

    use anyhow::{Context, Result, bail};
    use objc2::rc::Retained;
    use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSBackingStoreType, NSBitmapImageRep, NSColor, NSDeviceRGBColorSpace, NSImage, NSImageView,
        NSView, NSWindow, NSWindowOrderingMode, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::Rect;

    pub(in crate::client) struct OverlaySurface {
        parent: Retained<NSWindow>,
        child: Retained<NSWindow>,
        image_view: Retained<NSImageView>,
        visible: bool,
    }

    impl OverlaySurface {
        pub(in crate::client) fn new(parent_window: &Window) -> Result<Self> {
            let mtm = MainThreadMarker::new().context("fullscreen overlay requires main thread")?;
            let view_ptr = match parent_window.window_handle()?.as_raw() {
                RawWindowHandle::AppKit(h) => h.ns_view.as_ptr().cast::<NSView>(),
                _ => bail!("fullscreen overlay requires an AppKit window"),
            };
            // SAFETY: raw NSView belongs to the live winit window on the main thread.
            let parent = unsafe { (&*view_ptr).window() }
                .context("AppKit view is not attached to an NSWindow")?;

            let zero = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
            // SAFETY: standard AppKit borderless window creation on the main thread.
            let child = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    zero,
                    NSWindowStyleMask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            // `NSWindow` defaults to `isReleasedWhenClosed = true`, which causes AppKit
            // to release the window on close/termination while `Retained<NSWindow>` also
            // drops it, leading to a double-release SIGSEGV when closing a session.
            // SAFETY: called on the main thread on a freshly initialized NSWindow.
            unsafe {
                child.setReleasedWhenClosed(false);
            }
            child.setOpaque(false);
            child.setHasShadow(false);
            child.setIgnoresMouseEvents(true);
            let clear = NSColor::clearColor();
            child.setBackgroundColor(Some(&clear));

            let image_view = NSImageView::initWithFrame(NSImageView::alloc(mtm), zero);
            child.setContentView(Some(&image_view));

            Ok(Self {
                parent,
                child,
                image_view,
                visible: false,
            })
        }

        pub(in crate::client) fn show(
            &mut self,
            rect: Rect,
            rgba: &[u8],
            scale_factor: f64,
        ) -> Result<()> {
            let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            };
            let w_pt = f64::from(rect.width) / scale;
            let h_pt = f64::from(rect.height) / scale;
            let x_pt = f64::from(rect.x) / scale;
            let y_top_pt = f64::from(rect.y) / scale;

            let content_h = self
                .parent
                .contentView()
                .map(|v| v.bounds().size.height)
                .unwrap_or_else(|| self.parent.frame().size.height);
            let local_rect = NSRect::new(
                NSPoint::new(x_pt, (content_h - y_top_pt - h_pt).max(0.0)),
                NSSize::new(w_pt, h_pt),
            );
            let screen_rect = self.parent.convertRectToScreen(local_rect);

            // SAFETY: NSBitmapImageRep allocates its own pixel buffer when planes is null.
            let rep = unsafe {
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(),
                    null_mut(),
                    rect.width as isize,
                    rect.height as isize,
                    8,
                    4,
                    true,
                    false,
                    NSDeviceRGBColorSpace,
                    (rect.width * 4) as isize,
                    32,
                )
            }
            .context("could not allocate NSBitmapImageRep")?;

            let dst_ptr = rep.bitmapData();
            if dst_ptr.is_null() {
                bail!("NSBitmapImageRep has no pixel buffer");
            }
            // SAFETY: rep owns width * height * 4 bytes of RGBA storage.
            let dst = unsafe { std::slice::from_raw_parts_mut(dst_ptr, rgba.len()) };
            for (src, out) in rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                let a = u16::from(src[3]);
                out[0] = ((u16::from(src[0]) * a) / 255) as u8;
                out[1] = ((u16::from(src[1]) * a) / 255) as u8;
                out[2] = ((u16::from(src[2]) * a) / 255) as u8;
                out[3] = src[3];
            }

            let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(w_pt, h_pt));
            image.addRepresentation(&rep);
            self.image_view.setImage(Some(&image));
            self.child.setFrame_display(screen_rect, true);
            if !self.visible {
                // Attaching as a child window keeps the overlay above the session
                // even inside native macOS fullscreen Spaces.
                // SAFETY: parent and child are valid main-thread NSWindows.
                unsafe {
                    self.parent
                        .addChildWindow_ordered(&self.child, NSWindowOrderingMode::Above);
                }
                self.visible = true;
            }
            Ok(())
        }

        pub(in crate::client) fn raise(&mut self) -> Result<()> {
            // Child windows added with NSWindowOrderingMode::Above stay above
            // the parent automatically without redrawing their bitmap.
            Ok(())
        }

        pub(in crate::client) fn hide(&mut self) -> Result<()> {
            if self.visible {
                self.parent.removeChildWindow(&self.child);
                self.child.orderOut(None);
                self.visible = false;
            }
            Ok(())
        }
    }

    impl Drop for OverlaySurface {
        fn drop(&mut self) {
            let _ = self.hide();
            self.child.close();
        }
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod platform {
    use anyhow::Result;
    use winit::window::Window;

    use super::Rect;

    pub(in crate::client) struct OverlaySurface;

    impl OverlaySurface {
        pub(in crate::client) fn new(_parent_window: &Window) -> Result<Self> {
            Ok(Self)
        }

        pub(in crate::client) fn show(
            &mut self,
            _rect: Rect,
            _rgba: &[u8],
            _scale_factor: f64,
        ) -> Result<()> {
            Ok(())
        }

        pub(in crate::client) fn raise(&mut self) -> Result<()> {
            Ok(())
        }

        pub(in crate::client) fn hide(&mut self) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_fullscreen_bar(captured: bool) -> (BarState, Instant) {
        let now = Instant::now();
        let mut bar = BarState::new();
        bar.set_layout(PhysicalSize::new(1920, 1080), 1.0);
        bar.set_focused(true);
        bar.set_captured(captured);
        bar.set_fullscreen(true, now);
        (bar, now)
    }

    #[test]
    fn button_shows_on_fullscreen_mouse_move_and_auto_hides_after_idle() {
        let (mut bar, t0) = setup_fullscreen_bar(false);
        assert!(bar.is_visible());
        assert_eq!(bar.next_deadline(), Some(t0 + AUTO_HIDE_DELAY));

        // Still visible before the deadline expires.
        assert!(!bar.poll_timeout(t0 + AUTO_HIDE_DELAY - Duration::from_millis(10)));
        assert!(bar.is_visible());

        // Auto-hides once idle timeout elapses.
        assert!(bar.poll_timeout(t0 + AUTO_HIDE_DELAY));
        assert!(!bar.is_visible());
        assert_eq!(bar.next_deadline(), None);

        // Moving the mouse anywhere in the window brings it back and restarts the timer.
        let t1 = t0 + AUTO_HIDE_DELAY + Duration::from_secs(1);
        let out = bar.on_cursor_moved(PhysicalPosition::new(400.0, 500.0), t1);
        assert!(out.visual_changed);
        assert!(!out.consume);
        assert!(bar.is_visible());
        assert_eq!(bar.next_deadline(), Some(t1 + AUTO_HIDE_DELAY));
    }

    #[test]
    fn button_stays_hidden_while_mouse_is_captured_in_game() {
        let (mut bar, t0) = setup_fullscreen_bar(true);
        assert!(!bar.is_visible());

        let out = bar.on_cursor_moved(PhysicalPosition::new(960.0, 24.0), t0);
        assert!(!out.visual_changed);
        assert!(!out.consume);
        assert!(!bar.is_visible());

        // Releasing capture lets mouse movement reveal the button again.
        bar.set_captured(false);
        let out = bar.on_cursor_moved(PhysicalPosition::new(960.0, 24.0), t0);
        assert!(out.visual_changed);
        assert!(out.consume);
        assert!(bar.is_visible());
        assert!(bar.is_hovered());

        // Re-entering capture immediately hides it.
        assert!(bar.set_captured(true));
        assert!(!bar.is_visible());
    }

    #[test]
    fn hovering_button_pauses_auto_hide_and_clicking_exits_fullscreen() {
        let (mut bar, t0) = setup_fullscreen_bar(false);
        let rect = bar.rect().expect("button rect");
        let center = PhysicalPosition::new(
            f64::from(rect.x) + f64::from(rect.width) / 2.0,
            f64::from(rect.y) + f64::from(rect.height) / 2.0,
        );

        let moved = bar.on_cursor_moved(center, t0);
        assert!(moved.consume);
        assert!(moved.hover_changed);
        assert!(bar.is_hovered());
        assert_eq!(bar.next_deadline(), None);

        // Does not auto-hide while hovered.
        assert!(!bar.poll_timeout(t0 + AUTO_HIDE_DELAY * 5));
        assert!(bar.is_visible());

        // Pressing and releasing Left Mouse Button consumes both events and triggers exit.
        let down = bar.on_mouse_input(MouseButton::Left, ElementState::Pressed, t0);
        assert!(down.consume);
        assert!(!down.exit_fullscreen);
        assert!(bar.is_pressed());

        let up = bar.on_mouse_input(MouseButton::Left, ElementState::Released, t0);
        assert!(up.consume);
        assert!(up.exit_fullscreen);
        assert!(!bar.is_visible());
    }

    #[test]
    fn cursor_leaving_window_or_focus_loss_hides_button_immediately() {
        let (mut bar, t0) = setup_fullscreen_bar(false);
        assert!(bar.is_visible());

        let (changed, _) = bar.on_cursor_left();
        assert!(changed);
        assert!(!bar.is_visible());

        bar.on_cursor_moved(PhysicalPosition::new(500.0, 500.0), t0);
        assert!(bar.is_visible());

        assert!(bar.set_focused(false));
        assert!(!bar.is_visible());
    }

    fn center(rect: Rect) -> PhysicalPosition<f64> {
        PhysicalPosition::new(
            f64::from(rect.x) + f64::from(rect.width) / 2.0,
            f64::from(rect.y) + f64::from(rect.height) / 2.0,
        )
    }

    #[test]
    fn alt_tab_switch_sits_beside_exit_button_when_shown() {
        let (mut bar, _) = setup_fullscreen_bar(false);
        let alone = bar.layout().expect("layout");
        assert_eq!(alone.keys, None);
        assert_eq!(alone.bar, alone.exit);

        assert!(bar.set_system_keys(Some(true)));
        let both = bar.layout().expect("layout");
        let keys = both.keys.expect("switch rect");
        assert!(keys.x > both.exit.x + both.exit.width as i32);
        assert_eq!(
            keys.x + keys.width as i32,
            both.bar.x + both.bar.width as i32
        );
        // The pair stays centered.
        assert_eq!(both.bar.x, ((1920 - both.bar.width) / 2) as i32);

        // A switch state change alone redraws but keeps the layout.
        assert!(bar.set_system_keys(Some(false)));
        assert_eq!(bar.layout(), Some(both));
        assert!(!bar.set_system_keys(Some(false)));

        // View-only sessions leave it out again.
        bar.set_system_keys(None);
        assert_eq!(bar.layout(), Some(alone));
    }

    #[test]
    fn narrow_windows_keep_only_the_exit_button() {
        let wide = layout(PhysicalSize::new(1920, 1080), 1.0, true).unwrap();
        assert!(wide.keys.is_some());
        let narrow = layout(PhysicalSize::new(200, 400), 1.0, true).unwrap();
        assert_eq!(narrow.keys, None);
        assert!(layout(PhysicalSize::new(100, 400), 1.0, true).is_none());
    }

    #[test]
    fn clicking_alt_tab_switch_toggles_and_keeps_bar_up() {
        let (mut bar, t0) = setup_fullscreen_bar(false);
        bar.set_system_keys(Some(true));
        let keys = bar.layout().unwrap().keys.unwrap();

        let moved = bar.on_cursor_moved(center(keys), t0);
        assert!(moved.consume);
        assert_eq!(bar.hovered_button(), Some(BarButton::SystemKeys));

        let down = bar.on_mouse_input(MouseButton::Left, ElementState::Pressed, t0);
        assert!(down.consume);
        assert_eq!(bar.pressed_button(), Some(BarButton::SystemKeys));
        let up = bar.on_mouse_input(MouseButton::Left, ElementState::Released, t0);
        assert!(up.consume);
        assert!(up.toggle_system_keys);
        assert!(!up.exit_fullscreen);
        assert!(bar.is_visible());

        // The exit button still exits.
        let exit = bar.layout().unwrap().exit;
        bar.on_cursor_moved(center(exit), t0);
        bar.on_mouse_input(MouseButton::Left, ElementState::Pressed, t0);
        let up = bar.on_mouse_input(MouseButton::Left, ElementState::Released, t0);
        assert!(up.exit_fullscreen);
        assert!(!up.toggle_system_keys);
    }

    #[test]
    fn press_on_one_button_and_release_on_the_other_does_nothing() {
        let (mut bar, t0) = setup_fullscreen_bar(false);
        bar.set_system_keys(Some(false));
        let l = bar.layout().unwrap();
        bar.on_cursor_moved(center(l.exit), t0);
        bar.on_mouse_input(MouseButton::Left, ElementState::Pressed, t0);
        bar.on_cursor_moved(center(l.keys.unwrap()), t0);
        let up = bar.on_mouse_input(MouseButton::Left, ElementState::Released, t0);
        assert!(up.consume);
        assert!(!up.exit_fullscreen);
        assert!(!up.toggle_system_keys);
    }

    #[test]
    fn bar_with_switch_is_transparent_between_buttons() {
        let l = layout(PhysicalSize::new(1920, 1080), 1.0, true).unwrap();
        let keys = l.keys.unwrap();
        let rgba = render_bar_rgba(&l, 1.0, None, None, true);
        let w = l.bar.width as usize;
        assert_eq!(rgba.len(), w * l.bar.height as usize * 4);
        let mid_y = l.bar.height as usize / 2;
        let alpha = |x: usize| rgba[(mid_y * w + x) * 4 + 3];
        let gap_x = (l.exit.width as usize + (keys.x - l.bar.x) as usize) / 2;
        assert_eq!(alpha(gap_x), 0);
        assert!(alpha(l.exit.width as usize / 2) > 200);
        assert!(alpha((keys.x - l.bar.x) as usize + keys.width as usize / 2) > 200);
    }

    #[test]
    fn switch_label_glyphs_are_all_drawn() {
        for ch in KEYS_LABEL
            .chars()
            .chain(LABEL.chars())
            .filter(|c| *c != ' ')
        {
            assert_ne!(glyph_5x7(ch), [0; 7], "missing glyph {ch:?}");
        }
    }

    #[test]
    fn render_button_rgba_draws_visible_pill_pixels() {
        let rgba = render_button_rgba(152, 34, 1.0, false, false);
        assert_eq!(rgba.len(), 152 * 34 * 4);
        // Top-left corner outside pill radius is transparent.
        assert_eq!(rgba[3], 0);
        // Center pixel inside pill is opaque/semi-opaque.
        let center = (17 * 152 + 76) * 4;
        assert!(rgba[center + 3] > 200);
    }
}
