//! Device-free Linux input, DPI, frame pacing, keymap translation, and winit IME models.
use crate::{Command, CursorShape, FrameReason, Modifiers, Point, Size, TextInput, Utf16Range};
use std::time::{Duration, Instant};
use winit::{
    event::{Ime, MouseButton, MouseScrollDelta, TouchPhase},
    keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
    window::CursorIcon,
};

pub(super) const BASE_DPI: u32 = 96;

pub(super) fn normalized_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0. {
        scale
    } else {
        1.
    }
}

pub(super) fn dpi_for_scale(scale: f64) -> u32 {
    (normalized_scale(scale) * f64::from(BASE_DPI))
        .round()
        .clamp(48., 960.) as u32
}

pub(super) fn pixels(points: f64, scale: f64) -> i32 {
    (points * normalized_scale(scale)).round() as i32
}

pub(super) fn logical_point(x: f64, y: f64, scale: f64) -> Point {
    let s = normalized_scale(scale);
    Point { x: x / s, y: y / s }
}

pub(super) fn logical_size(width: u32, height: u32, scale: f64) -> Size {
    let s = normalized_scale(scale);
    Size {
        width: f64::from(width) / s,
        height: f64::from(height) / s,
    }
}

pub(super) fn cursor_icon(shape: CursorShape) -> CursorIcon {
    match shape {
        CursorShape::Arrow => CursorIcon::Default,
        CursorShape::IBeam => CursorIcon::Text,
        CursorShape::ResizeHorizontal => CursorIcon::EwResize,
        CursorShape::ResizeVertical => CursorIcon::NsResize,
    }
}

pub(super) fn mouse_button_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        MouseButton::Other(code) => usize::from(code).max(5),
    }
}

#[derive(Default)]
pub(super) struct Frames {
    dirty: Option<FrameReason>,
    deadline: Option<Instant>,
    next_tick: Option<Instant>,
    animating: bool,
}

impl Frames {
    pub(super) fn request(&mut self, reason: FrameReason) {
        if self.dirty.is_none() || reason != FrameReason::DisplayLink {
            self.dirty = Some(reason);
        }
    }

    pub(super) fn at(&mut self, deadline: Instant) {
        self.deadline = Some(self.deadline.map_or(deadline, |old| old.min(deadline)));
    }

    pub(super) fn animate(&mut self, active: bool) {
        self.animating = active;
    }

    pub(super) fn wake(&self, now: Instant) -> Option<Instant> {
        let paced = (self.dirty.is_some() || self.animating).then(|| self.next_tick.unwrap_or(now));
        self.deadline.into_iter().chain(paced).min()
    }

    pub(super) fn take(&mut self, now: Instant, period: Duration) -> Option<FrameReason> {
        let timer = self.deadline.is_some_and(|at| at <= now);
        if !timer && self.wake(now).is_none_or(|at| at > now) {
            return None;
        }
        if timer {
            self.deadline = None;
        }
        self.next_tick = Some(now + period);
        self.dirty.take().or(Some(if self.animating || !timer {
            FrameReason::DisplayLink
        } else {
            FrameReason::Timer
        }))
    }
}

/// Maps `winit` hardware keycodes to Velocity's shared macOS virtual-keycode namespace.
/// Physical Ctrl maps to logical Command (`55` / `54`), matching Windows PC keymap semantics;
/// physical Super maps to `59` / `62` so Linux `super+...` bindings remain distinct.
pub(super) fn physical_key(key: PhysicalKey) -> u16 {
    let PhysicalKey::Code(code) = key else {
        return 0x3ff;
    };
    match code {
        KeyCode::ShiftLeft => 56,
        KeyCode::ShiftRight => 60,
        KeyCode::ControlLeft => 55,
        KeyCode::ControlRight => 54,
        KeyCode::AltLeft => 58,
        KeyCode::AltRight => 61,
        KeyCode::SuperLeft => 59,
        KeyCode::SuperRight => 62,
        KeyCode::Enter => 36,
        KeyCode::NumpadEnter => 76,
        KeyCode::Space => 49,
        KeyCode::Tab => 48,
        KeyCode::Backspace => 51,
        KeyCode::Delete => 117,
        KeyCode::Escape => 53,
        KeyCode::ArrowLeft => 123,
        KeyCode::ArrowRight => 124,
        KeyCode::ArrowDown => 125,
        KeyCode::ArrowUp => 126,
        KeyCode::Home => 115,
        KeyCode::End => 119,
        KeyCode::PageUp => 116,
        KeyCode::PageDown => 121,
        KeyCode::NumpadDecimal | KeyCode::NumpadComma => 65,
        KeyCode::NumpadMultiply => 67,
        KeyCode::NumpadAdd => 69,
        KeyCode::NumpadDivide => 75,
        KeyCode::NumpadSubtract => 78,
        KeyCode::NumpadEqual => 81,
        KeyCode::Numpad0 => 82,
        KeyCode::Numpad1 => 83,
        KeyCode::Numpad2 => 84,
        KeyCode::Numpad3 => 85,
        KeyCode::Numpad4 => 86,
        KeyCode::Numpad5 => 87,
        KeyCode::Numpad6 => 88,
        KeyCode::Numpad7 => 89,
        KeyCode::Numpad8 => 91,
        KeyCode::Numpad9 => 92,
        KeyCode::F1 => 122,
        KeyCode::F2 => 120,
        KeyCode::F3 => 99,
        KeyCode::F4 => 118,
        KeyCode::F5 => 96,
        KeyCode::F6 => 97,
        KeyCode::F7 => 98,
        KeyCode::F8 => 100,
        KeyCode::F9 => 101,
        KeyCode::F10 => 109,
        KeyCode::F11 => 103,
        KeyCode::F12 => 111,
        KeyCode::F13 => 105,
        KeyCode::F14 => 107,
        KeyCode::F15 => 113,
        other => 0x200 | ((other as u16) & 0x1ff),
    }
}

pub(super) fn is_modifier_key(physical: PhysicalKey, logical: &Key) -> bool {
    matches!(
        physical,
        PhysicalKey::Code(
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        )
    ) || matches!(
        logical,
        Key::Named(
            NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Super
                | NamedKey::Meta
        )
    )
}

/// Tracks left/right modifier press state while reconciling against winit's aggregate
/// `ModifiersState` so focus changes can never leave stale device-side bits set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ModifierSides {
    pub(super) lshift: bool,
    pub(super) rshift: bool,
    pub(super) lctrl: bool,
    pub(super) rctrl: bool,
    pub(super) lalt: bool,
    pub(super) ralt: bool,
    pub(super) lsuper: bool,
    pub(super) rsuper: bool,
    pub(super) alt_graph: bool,
}

impl ModifierSides {
    pub(super) fn update_key(&mut self, physical: PhysicalKey, logical: &Key, down: bool) {
        if matches!(logical, Key::Named(NamedKey::AltGraph)) {
            self.alt_graph = down;
        }
        if let PhysicalKey::Code(code) = physical {
            match code {
                KeyCode::ShiftLeft => self.lshift = down,
                KeyCode::ShiftRight => self.rshift = down,
                KeyCode::ControlLeft => self.lctrl = down,
                KeyCode::ControlRight => self.rctrl = down,
                KeyCode::AltLeft => self.lalt = down,
                KeyCode::AltRight => {
                    if !matches!(logical, Key::Named(NamedKey::AltGraph)) {
                        self.ralt = down;
                    }
                }
                KeyCode::SuperLeft => self.lsuper = down,
                KeyCode::SuperRight => self.rsuper = down,
                _ => {}
            }
        }
    }

    pub(super) fn reconcile(&mut self, state: ModifiersState) {
        if !state.shift_key() {
            self.lshift = false;
            self.rshift = false;
        }
        if !state.control_key() {
            self.lctrl = false;
            self.rctrl = false;
        }
        if !state.alt_key() {
            self.lalt = false;
            self.ralt = false;
        }
        if !state.super_key() {
            self.lsuper = false;
            self.rsuper = false;
        }
    }

    /// Converts current state into `Modifiers`. Physical Ctrl maps to logical Command
    /// (`1 << 20`, sides `0x8` / `0x10`) so `Ctrl+Click` adds carets rather than opening
    /// a Mac `Control+Click` context menu. `include_super` exposes physical Super as
    /// `1 << 18` for keyboard bindings while keeping mouse clicks clean.
    pub(super) fn to_modifiers(self, state: ModifiersState, include_super: bool) -> Modifiers {
        let mut bits = 0u64;
        if state.shift_key() || self.lshift || self.rshift {
            bits |= 1 << 17;
            if self.lshift || (!self.rshift && state.shift_key()) {
                bits |= 0x2;
            }
            if self.rshift {
                bits |= 0x4;
            }
        }
        if !self.alt_graph {
            if state.control_key() || self.lctrl || self.rctrl {
                bits |= 1 << 20;
                if self.lctrl || (!self.rctrl && state.control_key()) {
                    bits |= 0x8;
                }
                if self.rctrl {
                    bits |= 0x10;
                }
            }
            if state.alt_key() || self.lalt || self.ralt {
                bits |= 1 << 19;
                if self.lalt || (!self.ralt && state.alt_key()) {
                    bits |= 0x20;
                }
                if self.ralt {
                    bits |= 0x40;
                }
            }
        }
        if include_super && (state.super_key() || self.lsuper || self.rsuper) {
            bits |= 1 << 18;
            if self.lsuper || (!self.rsuper && state.super_key()) {
                bits |= 0x1;
            }
            if self.rsuper {
                bits |= 0x2000;
            }
        }
        Modifiers(bits)
    }
}

pub(super) fn system_wm_chord(physical: PhysicalKey, flags: Modifiers) -> bool {
    flags.option()
        && !flags.command()
        && !flags.shift()
        && matches!(physical, PhysicalKey::Code(KeyCode::F4 | KeyCode::Space))
}

pub(super) fn responder(logical: &Key, physical: PhysicalKey, m: Modifiers) -> Option<Command> {
    if m.option() || m.control() {
        return None;
    }
    let extend = m.shift();
    let word = m.command();
    match (logical, physical, word) {
        (Key::Named(NamedKey::Backspace), _, false)
        | (_, PhysicalKey::Code(KeyCode::Backspace), false) => Some(Command::DeleteBackward),
        (Key::Named(NamedKey::Delete), _, false)
        | (_, PhysicalKey::Code(KeyCode::Delete), false) => Some(Command::DeleteForward),
        (Key::Named(NamedKey::Backspace), _, true)
        | (_, PhysicalKey::Code(KeyCode::Backspace), true) => Some(Command::DeleteWord(false)),
        (Key::Named(NamedKey::Delete), _, true) | (_, PhysicalKey::Code(KeyCode::Delete), true) => {
            Some(Command::DeleteWord(true))
        }
        (Key::Named(NamedKey::ArrowLeft), _, false)
        | (_, PhysicalKey::Code(KeyCode::ArrowLeft), false) => Some(Command::Left(extend)),
        (Key::Named(NamedKey::ArrowRight), _, false)
        | (_, PhysicalKey::Code(KeyCode::ArrowRight), false) => Some(Command::Right(extend)),
        (Key::Named(NamedKey::ArrowLeft), _, true)
        | (_, PhysicalKey::Code(KeyCode::ArrowLeft), true) => Some(Command::WordLeft(extend)),
        (Key::Named(NamedKey::ArrowRight), _, true)
        | (_, PhysicalKey::Code(KeyCode::ArrowRight), true) => Some(Command::WordRight(extend)),
        (Key::Named(NamedKey::ArrowUp), _, false)
        | (_, PhysicalKey::Code(KeyCode::ArrowUp), false) => Some(Command::Up(extend)),
        (Key::Named(NamedKey::ArrowDown), _, false)
        | (_, PhysicalKey::Code(KeyCode::ArrowDown), false) => Some(Command::Down(extend)),
        (Key::Named(NamedKey::Home), _, false) | (_, PhysicalKey::Code(KeyCode::Home), false) => {
            Some(Command::Home(extend))
        }
        (Key::Named(NamedKey::End), _, false) | (_, PhysicalKey::Code(KeyCode::End), false) => {
            Some(Command::End(extend))
        }
        (Key::Named(NamedKey::Home), _, true) | (_, PhysicalKey::Code(KeyCode::Home), true) => {
            Some(Command::DocumentStart(extend))
        }
        (Key::Named(NamedKey::End), _, true) | (_, PhysicalKey::Code(KeyCode::End), true) => {
            Some(Command::DocumentEnd(extend))
        }
        (Key::Named(NamedKey::PageUp), _, true) | (_, PhysicalKey::Code(KeyCode::PageUp), true) => {
            Some(Command::ScrollPage(false))
        }
        (Key::Named(NamedKey::PageDown), _, true)
        | (_, PhysicalKey::Code(KeyCode::PageDown), true) => Some(Command::ScrollPage(true)),
        (Key::Named(NamedKey::PageUp), _, false)
        | (_, PhysicalKey::Code(KeyCode::PageUp), false)
            if extend =>
        {
            Some(Command::SelectPage(false))
        }
        (Key::Named(NamedKey::PageDown), _, false)
        | (_, PhysicalKey::Code(KeyCode::PageDown), false)
            if extend =>
        {
            Some(Command::SelectPage(true))
        }
        (Key::Named(NamedKey::PageUp), _, false)
        | (_, PhysicalKey::Code(KeyCode::PageUp), false) => Some(Command::PageUp),
        (Key::Named(NamedKey::PageDown), _, false)
        | (_, PhysicalKey::Code(KeyCode::PageDown), false) => Some(Command::PageDown),
        (Key::Named(NamedKey::Enter), _, false)
        | (_, PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter), false) => {
            Some(Command::Newline)
        }
        (Key::Named(NamedKey::Tab), _, false) | (_, PhysicalKey::Code(KeyCode::Tab), false) => {
            Some(if extend {
                Command::Backtab
            } else {
                Command::Tab
            })
        }
        (Key::Named(NamedKey::Escape), _, false)
        | (_, PhysicalKey::Code(KeyCode::Escape), false) => Some(Command::Cancel),
        (_, _, true) => {
            let letter = match logical {
                Key::Character(s) => s.chars().next().map(|c| c.to_ascii_lowercase()),
                _ => None,
            }
            .or(match physical {
                PhysicalKey::Code(KeyCode::KeyA) => Some('a'),
                PhysicalKey::Code(KeyCode::KeyC) => Some('c'),
                PhysicalKey::Code(KeyCode::KeyV) => Some('v'),
                PhysicalKey::Code(KeyCode::KeyX) => Some('x'),
                PhysicalKey::Code(KeyCode::KeyY) => Some('y'),
                PhysicalKey::Code(KeyCode::KeyZ) => Some('z'),
                _ => None,
            })?;
            match letter {
                'a' if !extend => Some(Command::SelectAll),
                'c' if !extend => Some(Command::Copy),
                'v' if !extend => Some(Command::Paste),
                'x' if !extend => Some(Command::Cut),
                'y' if !extend => Some(Command::Redo),
                'z' if extend => Some(Command::Redo),
                'z' => Some(Command::Undo),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn scroll_deltas(
    delta: MouseScrollDelta,
    phase: TouchPhase,
    scale: f64,
) -> (f64, f64, bool, u64) {
    let phase_mask = match phase {
        TouchPhase::Started => 1,
        TouchPhase::Moved => 4,
        TouchPhase::Ended => 8,
        TouchPhase::Cancelled => 16,
    };
    match delta {
        MouseScrollDelta::LineDelta(dx, dy) => (f64::from(dx) * 3., f64::from(dy) * 3., false, 0),
        MouseScrollDelta::PixelDelta(pos) => {
            let s = normalized_scale(scale);
            (pos.x / s, pos.y / s, true, phase_mask)
        }
    }
}

#[derive(Default)]
pub(super) struct Clicks {
    previous: Option<(usize, Instant, Point)>,
    count: usize,
}

impl Clicks {
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);
    const TOLERANCE_POINTS: f64 = 4.;

    pub(super) fn press(&mut self, button: usize, now: Instant, position: Point) -> usize {
        self.count = if self.previous.is_some_and(|(old_button, old_at, old_pos)| {
            button == old_button
                && now.saturating_duration_since(old_at) <= Self::DOUBLE_CLICK_WINDOW
                && (position.x - old_pos.x).abs() <= Self::TOLERANCE_POINTS
                && (position.y - old_pos.y).abs() <= Self::TOLERANCE_POINTS
        }) {
            self.count % 3 + 1
        } else {
            1
        };
        self.previous = Some((button, now, position));
        self.count
    }
}

/// Converts winit's UTF-8 byte-indexed preedit cursor `(begin, end)` into UTF-16 code units.
pub(super) fn preedit_utf16_selection(text: &str, cursor: Option<(usize, usize)>) -> Utf16Range {
    let total_utf16 = text.encode_utf16().count();
    let Some((raw_start, raw_end)) = cursor else {
        return Utf16Range::new(total_utf16, 0);
    };
    let start_byte = text.floor_char_boundary(raw_start.min(text.len()));
    let end_byte = text
        .floor_char_boundary(raw_end.min(text.len()))
        .max(start_byte);
    let start_utf16 = text[..start_byte].encode_utf16().count();
    let length_utf16 = text[start_byte..end_byte].encode_utf16().count();
    Utf16Range::new(start_utf16, length_utf16)
}

/// Stateful adapter from `winit::event::Ime` (`Enabled`, `Preedit`, `Commit`, `Disabled`)
/// to Velocity's `TextInput` events.
///
/// Winit documents that right before `Ime::Commit` it emits an empty `Ime::Preedit("", _)`.
/// Turning an empty `Preedit` into `TextInput::Discard` removes the transient marked range
/// without creating a spurious undo step before `TextInput::Insert` commits the final text,
/// and also cleanly cancels preedit when the user aborts composition without committing.
#[derive(Debug, Default)]
pub(super) struct ImeState {
    pub(super) enabled: bool,
    pub(super) marked: bool,
}

impl ImeState {
    pub(super) fn active(&self) -> bool {
        self.marked
    }

    pub(super) fn apply(&mut self, event: Ime) -> Option<TextInput> {
        match event {
            Ime::Enabled => {
                self.enabled = true;
                None
            }
            Ime::Preedit(text, cursor) => {
                self.enabled = true;
                if text.is_empty() {
                    std::mem::take(&mut self.marked).then_some(TextInput::Discard)
                } else {
                    let selected = preedit_utf16_selection(&text, cursor);
                    self.marked = true;
                    Some(TextInput::Marked {
                        text,
                        selected,
                        replacement: None,
                    })
                }
            }
            Ime::Commit(text) => {
                self.marked = false;
                (!text.is_empty()).then_some(TextInput::Insert {
                    text,
                    replacement: None,
                })
            }
            Ime::Disabled => {
                self.enabled = false;
                std::mem::take(&mut self.marked).then_some(TextInput::Discard)
            }
        }
    }

    pub(super) fn reset(&mut self) -> Option<TextInput> {
        std::mem::take(&mut self.marked).then_some(TextInput::Discard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_maps_to_command_altgr_clears_shortcut_bits_and_mouse_omits_super() {
        let mut sides = ModifierSides::default();
        sides.update_key(
            PhysicalKey::Code(KeyCode::ControlLeft),
            &Key::Named(NamedKey::Control),
            true,
        );
        let kb = sides.to_modifiers(ModifiersState::CONTROL, true);
        assert!(kb.command() && !kb.control());
        assert!(kb.sides()[6] && !kb.sides()[7]);
        assert_eq!(
            responder(
                &Key::Named(NamedKey::Home),
                PhysicalKey::Code(KeyCode::Home),
                kb
            ),
            Some(Command::DocumentStart(false))
        );
        assert_eq!(
            responder(
                &Key::Character("z".into()),
                PhysicalKey::Code(KeyCode::KeyZ),
                kb
            ),
            Some(Command::Undo)
        );

        // Shift+Ctrl+Z produces Redo.
        sides.update_key(
            PhysicalKey::Code(KeyCode::ShiftRight),
            &Key::Named(NamedKey::Shift),
            true,
        );
        let shift_ctrl = sides.to_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT, true);
        assert!(shift_ctrl.shift() && shift_ctrl.sides()[1]);
        assert_eq!(
            responder(
                &Key::Character("Z".into()),
                PhysicalKey::Code(KeyCode::KeyZ),
                shift_ctrl
            ),
            Some(Command::Redo)
        );

        // AltGr suppresses Ctrl+Alt shortcut bits while keeping Shift.
        sides.update_key(
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::AltGraph),
            true,
        );
        let altgr = sides.to_modifiers(
            ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SHIFT,
            true,
        );
        assert!(altgr.shift() && !altgr.command() && !altgr.option());

        // Physical Super is exposed on keyboard events (bit 18) but omitted on mouse events.
        let mut sup = ModifierSides::default();
        sup.update_key(
            PhysicalKey::Code(KeyCode::SuperLeft),
            &Key::Named(NamedKey::Super),
            true,
        );
        assert!(sup.to_modifiers(ModifiersState::SUPER, true).control());
        assert!(!sup.to_modifiers(ModifiersState::SUPER, false).control());
    }

    #[test]
    fn physical_keycodes_match_velocity_keymap_table() {
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::Enter)), 36);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::NumpadEnter)), 76);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::Escape)), 53);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::Tab)), 48);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::Backspace)), 51);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::Delete)), 117);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::F10)), 109);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::F12)), 111);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::ArrowLeft)), 123);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::ControlLeft)), 55);
        assert_eq!(physical_key(PhysicalKey::Code(KeyCode::SuperLeft)), 59);
    }

    #[test]
    fn winit_ime_converts_utf8_byte_cursors_to_utf16_and_handles_preedit_commit_cancel() {
        // "a🦀你": 'a' = 1 byte / 1 utf16, '🦀' = 4 bytes / 2 utf16, '你' = 3 bytes / 1 utf16.
        let sample = "a🦀你";
        assert_eq!(
            preedit_utf16_selection(sample, Some((1, 5))),
            Utf16Range::new(1, 2)
        );
        // Mid-scalar byte offset safely snaps to scalar boundary instead of panicking.
        assert_eq!(
            preedit_utf16_selection(sample, Some((3, 8))),
            Utf16Range::new(1, 3)
        );
        assert_eq!(preedit_utf16_selection(sample, None), Utf16Range::new(4, 0));

        let mut ime = ImeState::default();
        assert_eq!(ime.apply(Ime::Enabled), None);
        assert!(ime.enabled && !ime.active());

        assert_eq!(
            ime.apply(Ime::Preedit("ni".into(), Some((2, 2)))),
            Some(TextInput::Marked {
                text: "ni".into(),
                selected: Utf16Range::new(2, 0),
                replacement: None,
            })
        );
        assert!(ime.active());

        // Winit sends empty Preedit right before Commit.
        assert_eq!(
            ime.apply(Ime::Preedit(String::new(), None)),
            Some(TextInput::Discard)
        );
        assert!(!ime.active());
        assert_eq!(
            ime.apply(Ime::Commit("你".into())),
            Some(TextInput::Insert {
                text: "你".into(),
                replacement: None,
            })
        );

        // A second empty Preedit with no active mark produces no redundant Discard.
        assert_eq!(ime.apply(Ime::Preedit(String::new(), None)), None);

        // Disabling IME mid-preedit discards the provisional text.
        let _ = ime.apply(Ime::Preedit("hao".into(), Some((3, 3))));
        assert_eq!(ime.apply(Ime::Disabled), Some(TextInput::Discard));
        assert!(!ime.enabled && !ime.active());
    }

    #[test]
    fn frame_scheduler_and_multiclick_detector_preserve_deadlines_and_triple_clicks() {
        let now = Instant::now();
        let period = Duration::from_millis(16);
        let deadline = now + Duration::from_millis(40);
        let mut frames = Frames::default();
        frames.request(FrameReason::Resize);
        frames.request(FrameReason::DisplayLink);
        frames.at(deadline);
        assert_eq!(frames.take(now, period), Some(FrameReason::Resize));
        assert_eq!(frames.wake(now), Some(deadline));
        assert_eq!(frames.take(deadline, period), Some(FrameReason::Timer));

        let mut clicks = Clicks::default();
        let pt = Point { x: 20., y: 30. };
        assert_eq!(clicks.press(0, now, pt), 1);
        assert_eq!(clicks.press(0, now + Duration::from_millis(120), pt), 2);
        assert_eq!(clicks.press(0, now + Duration::from_millis(240), pt), 3);
        assert_eq!(clicks.press(0, now + Duration::from_millis(320), pt), 1);
        assert_eq!(
            clicks.press(
                0,
                now + Duration::from_millis(360),
                Point { x: 90., y: 30. }
            ),
            1
        );
    }

    #[test]
    fn scroll_deltas_distinguish_wheel_lines_and_smooth_touchpad_points() {
        let (dx, dy, precise, phase) =
            scroll_deltas(MouseScrollDelta::LineDelta(0., -1.), TouchPhase::Moved, 2.);
        assert_eq!((dx, dy, precise, phase), (0., -3., false, 0));

        let (px, py, precise, phase) = scroll_deltas(
            MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(12., -36.)),
            TouchPhase::Started,
            2.,
        );
        assert_eq!((px, py, precise, phase), (6., -18., true, 1));
    }
}
