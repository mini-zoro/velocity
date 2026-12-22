//! Winit keyboard, pointer, scroll, and IME translation for a Linux `Host`.
use super::{Event, Host, LAST_PROMPT_INPUT, menu, model};
use crate::{
    CursorShape, FrameReason, KeyEvent, KeyState, MouseEvent, MouseKind, ScrollEvent, TextInput,
};
use std::{rc::Rc, time::Instant};
use winit::{
    dpi::{LogicalPosition, LogicalSize, PhysicalPosition},
    event::{
        ElementState, Ime, KeyEvent as WinitKeyEvent, MouseButton, MouseScrollDelta, TouchPhase,
    },
    event_loop::ActiveEventLoop,
    keyboard::{Key, KeyCode, NamedKey, PhysicalKey},
    platform::modifier_supplement::KeyEventExtModifierSupplement,
};

impl Host {
    pub(super) fn handle_keyboard_input(
        self: &Rc<Self>,
        event_loop: &ActiveEventLoop,
        event: &WinitKeyEvent,
        is_synthetic: bool,
    ) {
        if is_synthetic || !self.ready.get() || self.closing.get() {
            return;
        }
        let down = event.state == ElementState::Pressed;
        if down {
            LAST_PROMPT_INPUT.set(Some(Instant::now()));
        }
        crate::memory_guard::note_input();
        crate::memory_pressure::note_activity();

        // Drain pending events before offering keys so the editor sees latest state.
        self.drain();
        if self.closing.get() {
            return;
        }

        let mut sides = self.sides.get();
        sides.update_key(event.physical_key, &event.logical_key, down);
        self.sides.set(sides);

        let is_alt_key = matches!(
            event.physical_key,
            PhysicalKey::Code(KeyCode::AltLeft | KeyCode::AltRight)
        ) || matches!(event.logical_key, Key::Named(NamedKey::Alt));
        let mods_state = self.modifiers_state.get();
        let flags = sides.to_modifiers(mods_state, true);

        // Track bare Alt tap (press & release with no other key or click in between)
        // to toggle the self-drawn menu bar without hijacking Alt+key bindings.
        if is_alt_key {
            if down {
                if !event.repeat
                    && !flags.command()
                    && !flags.shift()
                    && !flags.control()
                    && !sides.alt_graph
                    && self.pressed.get() == 0
                {
                    self.bare_alt.set(true);
                }
            } else if self.bare_alt.replace(false) && !self.ime.borrow().active() {
                self.toggle_menu_bar(event_loop, None);
                return;
            }
        } else if down {
            self.bare_alt.set(false);
        }

        // Active IME preedit owns key events until composition commits or cancels.
        if self.ime.borrow().active() {
            return;
        }

        if !sides.alt_graph && !model::system_wm_chord(event.physical_key, flags) {
            if self.menu_open() {
                if down {
                    self.dispatch_menu_key(
                        event_loop,
                        event.physical_key,
                        &event.logical_key,
                        mods_state,
                    );
                }
                self.drain();
                return;
            }
            if down
                && !flags.command()
                && !flags.shift()
                && !flags.control()
                && (matches!(event.physical_key, PhysicalKey::Code(KeyCode::F10))
                    || matches!(event.logical_key, Key::Named(NamedKey::F10)))
                && self.has_menu_bar()
            {
                self.toggle_menu_bar(event_loop, None);
                return;
            }
            if down
                && flags.option()
                && !flags.command()
                && !flags.shift()
                && !flags.control()
                && let Some(ch) = key_base_char(event)
                && let Some(idx) = menu::bar_mnemonic_index(&self.menu_entries.borrow(), ch)
            {
                self.toggle_menu_bar(event_loop, Some(idx));
                return;
            }
        }

        let is_modifier = model::is_modifier_key(event.physical_key, &event.logical_key);
        let (characters, characters_ignoring_modifiers) = if is_modifier {
            (String::new(), String::new())
        } else {
            (key_characters(event), key_ignoring_modifiers(event))
        };

        let now = Instant::now();
        let key_event = KeyEvent {
            physical_code: model::physical_key(event.physical_key),
            characters,
            characters_ignoring_modifiers,
            modifiers: flags,
            repeat: down && event.repeat,
            timestamp: self.timestamp_seconds(now),
            received: now,
            state: if is_modifier {
                KeyState::FlagsChanged
            } else if down {
                KeyState::Down
            } else {
                KeyState::Up
            },
        };

        let consumed = self
            .with_app(|app, w| app.on_key(w, key_event))
            .unwrap_or(false);
        self.flush_ime_discard();
        self.flush_ime_anchor();
        if is_modifier || !down {
            self.drain();
            return;
        }
        if consumed {
            self.request(FrameReason::Input);
            self.drain();
            return;
        }

        if let Some(command) = model::responder(&event.logical_key, event.physical_key, flags) {
            self.enqueue(Event::Command(command));
            self.request(FrameReason::Input);
            self.drain();
            return;
        }

        // Printable text insertion when neither Ctrl nor Super nor non-AltGr Alt is held.
        if !flags.command()
            && !flags.control()
            && (!flags.option() || sides.alt_graph)
            && let Some(text) = event.text.as_deref()
            && !text.is_empty()
            && !text.chars().all(char::is_control)
        {
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                self.push_text_input(TextInput::Insert {
                    text: clean,
                    replacement: None,
                });
            }
        }
        self.drain();
    }

    pub(super) fn handle_ime_event(self: &Rc<Self>, event: Ime) {
        if !self.ready.get()
            || self.closing.get()
            || self.ime_discard_pending.get()
            || self.ime_discarding.get()
        {
            return;
        }
        let suppress = self
            .app
            .try_borrow()
            .ok()
            .and_then(|slot| slot.as_ref().map(|app| app.suppress_native_composition()))
            .unwrap_or(false);
        if suppress && matches!(&event, Ime::Preedit(text, _) if !text.is_empty()) {
            self.ime_discard_pending.set(true);
            self.flush_ime_discard();
            return;
        }
        if let Some(input) = self.ime.borrow_mut().apply(event) {
            self.push_text_input(input);
            self.drain();
        } else {
            self.ime_anchor_dirty.set(true);
            self.flush_ime_anchor();
        }
    }

    pub(super) fn handle_cursor_moved(self: &Rc<Self>, position: PhysicalPosition<f64>) {
        if !self.ready.get() || self.closing.get() {
            return;
        }
        self.physical_cursor
            .set((position.x.round() as i32, position.y.round() as i32));
        let scale = self.scale.get();
        let logical = model::logical_point(position.x, position.y, scale);
        self.cursor.set(logical);

        if self.pointer_hidden.replace(false)
            && let Some(window) = self.window.borrow().as_ref()
        {
            window.set_cursor_visible(true);
        }

        if self.menu_open() {
            return;
        }

        let desired_shape = self
            .app
            .try_borrow()
            .ok()
            .and_then(|slot| slot.as_ref().map(|app| app.cursor_at(logical)))
            .unwrap_or(CursorShape::Arrow);
        if self.cursor_shape.replace(desired_shape) != desired_shape
            && let Some(window) = self.window.borrow().as_ref()
        {
            window.set_cursor(model::cursor_icon(desired_shape));
        }

        let pressed = self.pressed.get();
        let (kind, button) = if pressed == 0 {
            (MouseKind::Move, 0)
        } else {
            (MouseKind::Drag, pressed.trailing_zeros() as usize)
        };
        let modifiers = self
            .sides
            .get()
            .to_modifiers(self.modifiers_state.get(), false);
        let now = Instant::now();
        self.enqueue(Event::Mouse(
            MouseEvent {
                button,
                kind,
                position: logical,
                click_count: 0,
                modifiers,
                timestamp: self.timestamp_seconds(now),
            },
            None,
        ));
        self.request(FrameReason::Input);
        self.drain();
    }

    pub(super) fn handle_mouse_input(self: &Rc<Self>, state: ElementState, button: MouseButton) {
        if !self.ready.get() || self.closing.get() {
            return;
        }
        self.bare_alt.set(false);
        let down = state == ElementState::Pressed;
        if down {
            LAST_PROMPT_INPUT.set(Some(Instant::now()));
            crate::memory_guard::note_input();
            crate::memory_pressure::note_activity();
        }
        if self.menu_open() {
            if down {
                self.close_menu();
            }
            return;
        }

        let button_idx = model::mouse_button_index(button);
        let mask = 1u8.checked_shl(button_idx as u32).unwrap_or(0);
        let now = Instant::now();
        let position = self.cursor.get();
        let modifiers = self
            .sides
            .get()
            .to_modifiers(self.modifiers_state.get(), false);

        let (kind, click_count, screen_origin) = if down {
            self.pressed.set(self.pressed.get() | mask);
            let count = self.clicks.borrow_mut().press(button_idx, now, position);
            (MouseKind::Down, count, Some(self.cursor_screen_point()))
        } else {
            self.pressed.set(self.pressed.get() & !mask);
            (MouseKind::Up, 0, None)
        };

        self.enqueue(Event::Mouse(
            MouseEvent {
                button: button_idx,
                kind,
                position,
                click_count,
                modifiers,
                timestamp: self.timestamp_seconds(now),
            },
            screen_origin,
        ));
        self.request(FrameReason::Input);
        self.drain();
    }

    pub(super) fn handle_mouse_wheel(self: &Rc<Self>, delta: MouseScrollDelta, phase: TouchPhase) {
        if !self.ready.get() || self.closing.get() {
            return;
        }
        LAST_PROMPT_INPUT.set(Some(Instant::now()));
        crate::memory_guard::note_input();
        crate::memory_pressure::note_activity();

        if self.menu_open() {
            self.scroll_open_menu(delta);
            return;
        }

        let (delta_x, delta_y, precise, phase_mask) =
            model::scroll_deltas(delta, phase, self.scale.get());
        if delta_x == 0. && delta_y == 0. {
            return;
        }
        let now = Instant::now();
        let modifiers = self
            .sides
            .get()
            .to_modifiers(self.modifiers_state.get(), false);
        self.enqueue(Event::Scroll(ScrollEvent {
            position: self.cursor.get(),
            delta_x,
            delta_y,
            precise,
            phase: phase_mask,
            momentum_phase: 0,
            modifiers,
            timestamp: self.timestamp_seconds(now),
        }));
        self.request(FrameReason::Input);
        self.drain();
    }

    pub(super) fn push_text_input(&self, input: TextInput) {
        crate::memory_pressure::note_activity();
        crate::memory_guard::note_input();
        self.enqueue(Event::Text(input));
        self.ime_anchor_dirty.set(true);
        self.request(FrameReason::Input);
    }

    pub(super) fn flush_ime_discard(&self) {
        if !self.ime_discard_pending.replace(false) {
            return;
        }
        let _ = self.ime.borrow_mut().reset();
        if let Some(window) = self.window.borrow().as_ref() {
            self.ime_discarding.set(true);
            window.set_ime_allowed(false);
            let allow = !self
                .app
                .try_borrow()
                .ok()
                .and_then(|slot| slot.as_ref().map(|app| app.suppress_native_composition()))
                .unwrap_or(false);
            if allow {
                window.set_ime_allowed(true);
            }
            self.ime_discarding.set(false);
            self.ime_allowed.set(allow);
        }
    }

    pub(super) fn sync_ime_suppression(&self, suppress: bool) {
        let want = !suppress;
        if self.ime_allowed.get() != want
            && let Some(window) = self.window.borrow().as_ref()
        {
            self.ime_discarding.set(true);
            window.set_ime_allowed(want);
            self.ime_discarding.set(false);
            self.ime_allowed.set(want);
        }
    }

    pub(super) fn flush_ime_anchor(&self) {
        if !self.ime_anchor_dirty.get() || self.closing.get() {
            return;
        }
        let Some(window) = self.window.borrow().clone() else {
            return;
        };
        let Some(anchor) = self.app.try_borrow().ok().and_then(|slot| {
            let app = slot.as_ref()?;
            let state = app.text_input_state();
            let rect = state
                .marked
                .map_or(state.caret, |mark| app.text_input_rect(mark).0);
            (rect.height > 0.).then(|| rect.clamped(self.size.get()))
        }) else {
            return;
        };
        self.ime_anchor_dirty.set(false);
        window.set_ime_cursor_area(
            LogicalPosition::new(anchor.x, anchor.y),
            LogicalSize::new(anchor.width.max(1.), anchor.height.max(1.)),
        );
    }

    fn cursor_screen_point(&self) -> crate::menu_view::Point {
        let (cx, cy) = self.physical_cursor.get();
        if let Some(window) = self.window.borrow().as_ref()
            && let Ok(inner) = window.inner_position()
        {
            return crate::menu_view::Point {
                x: inner.x.saturating_add(cx),
                y: inner.y.saturating_add(cy),
            };
        }
        crate::menu_view::Point { x: cx, y: cy }
    }
}

fn key_characters(event: &WinitKeyEvent) -> String {
    event
        .text_with_all_modifiers()
        .or(event.text.as_deref())
        .unwrap_or_default()
        .to_owned()
}

fn key_ignoring_modifiers(event: &WinitKeyEvent) -> String {
    if let Key::Character(s) = &event.logical_key
        && !s.chars().any(char::is_control)
    {
        return s.to_string();
    }
    match event.key_without_modifiers() {
        Key::Character(s) if !s.chars().any(char::is_control) => s.to_string(),
        Key::Named(NamedKey::Space) => " ".into(),
        _ => String::new(),
    }
}

fn key_base_char(event: &WinitKeyEvent) -> Option<char> {
    if let Key::Character(s) = &event.logical_key
        && let Some(c) = s.chars().next().filter(|c| !c.is_control())
    {
        return Some(c);
    }
    match event.key_without_modifiers() {
        Key::Character(s) => s.chars().next().filter(|c| !c.is_control()),
        _ => None,
    }
}
