//! Per-window HMENU trees. Only snapshot app state before entering a native
//! tracking loop, and copy the command payload before queuing it.
//!
//! Every item is owner-drawn in the colors of the window's title bar, because
//! Win32 has no dark menu bar. Items keep their text so that mnemonics,
//! keyboard navigation and UI Automation names still come from the system.
use super::{Event, Host, WindowHandle, wide};
use crate::{
    AppHandler, Appearance, MenuEntry,
    menu_skin::{self, MenuPalette, Rgb},
    requests::MenuCommand,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::atomic::{AtomicUsize, Ordering},
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, ClientToScreen, CreateCompatibleDC,
        CreateDIBSection, CreateFontIndirectW, CreatePen, CreateSolidBrush, DEFAULT_GUI_FONT,
        DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_HIDEPREFIX, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
        DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, ExcludeClipRect, FillRect,
        GetDC, GetStockObject, GetWindowDC, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, PS_SOLID,
        Polyline, ReleaseDC, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    UI::{
        Controls::{
            DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_CHECKED, ODS_DISABLED, ODS_GRAYED, ODS_HOTLIGHT,
            ODS_INACTIVE, ODS_NOACCEL, ODS_SELECTED,
        },
        HiDpi::{GetSystemMetricsForDpi, SystemParametersInfoForDpi},
        WindowsAndMessaging::*,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Named(MenuCommand),
    Minimize,
    Zoom,
    BringAll,
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
struct Item {
    label: String,
    action: Option<Action>,
    enabled: bool,
    checked: bool,
    children: Vec<Item>,
}

fn accelerator(chord: &str) -> String {
    let (modifiers, key) = chord.rsplit_once('+').unwrap_or(("", chord));
    let mut shown = Vec::new();
    for modifier in modifiers.split('+') {
        let label = match modifier {
            "super" | "command" | "cmd" | "control" | "ctrl" | "primary" => "Ctrl",
            "alt" | "option" => "Alt",
            "shift" => "Shift",
            "" => continue,
            _ => modifier,
        };
        if !shown.contains(&label) {
            shown.push(label);
        }
    }
    let key = match key {
        "enter" => "Enter".into(),
        "escape" => "Esc".into(),
        "backspace" => "Backspace".into(),
        "space" => "Space".into(),
        "tab" => "Tab".into(),
        "delete" => "Del".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "pageup" => "PgUp".into(),
        "pagedown" => "PgDn".into(),
        "" => "+".into(),
        _ => key.to_uppercase(),
    };
    shown.push(&key);
    shown.join("+")
}

fn key_hint(hint: &str) -> String {
    hint.split(", ")
        .map(|chord| {
            // The shared hint formatter uses Super on Windows for the logical
            // command bit. Unlike a MenuEntry shortcut, these labels are cased.
            chord.replace("Super+", "Ctrl+").replace("Cmd+", "Ctrl+")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn label(caption: &str, mnemonic: Option<char>) -> String {
    // Literal ampersands in translated captions, file names and command labels.
    let caption = caption.replace('&', "&&").replace(['\t', '\n', '\r'], " ");
    let Some(key) = mnemonic.filter(char::is_ascii_alphanumeric) else {
        return caption;
    };
    if let Some(at) = caption.find(|c: char| c.eq_ignore_ascii_case(&key)) {
        let mut caption = caption;
        caption.insert(at, '&');
        caption
    } else {
        format!("{caption} (&{})", key.to_ascii_uppercase())
    }
}

fn model(app: &dyn AppHandler, entries: &[MenuEntry]) -> Vec<Item> {
    let mut result = Vec::<Item>::new();
    for entry in entries {
        if entry.caption == "-" {
            if result.last().is_some_and(|item| item.label != "-") {
                result.push(Item {
                    label: "-".into(),
                    action: None,
                    enabled: false,
                    checked: false,
                    children: Vec::new(),
                });
            }
            continue;
        }
        let caption = app.menu_caption(&entry.id).unwrap_or(&entry.caption);
        let action = match entry.command.as_deref() {
            Some("native_minimize") => Some(Action::Minimize),
            Some("native_zoom") => Some(Action::Zoom),
            Some("native_bring_all_to_front") => Some(Action::BringAll),
            Some("native_quit") => Some(Action::Quit),
            Some("native_services" | "native_hide" | "native_hide_others" | "native_show_all") => {
                continue;
            }
            Some(name) if app.command_visible(name, &entry.args) => {
                Some(Action::Named(MenuCommand {
                    name: name.into(),
                    args: entry.args.clone(),
                }))
            }
            Some(_) => continue,
            None => None,
        };
        let children = model(app, &entry.children);
        if children.is_empty() && action.is_none() {
            continue;
        }
        let (enabled, checked) = match &action {
            Some(Action::Named(command)) => (
                app.command_enabled(&command.name, &command.args),
                app.command_checked(&command.name, &command.args),
            ),
            _ => (true, false),
        };
        let mut label = label(caption, entry.mnemonic);
        if let Some(shortcut) = &entry.shortcut {
            label.push('\t');
            label.push_str(&accelerator(shortcut));
        } else if let Some(hint) = &entry.shortcut_hint {
            label.push('\t');
            label.push_str(&key_hint(hint));
        }
        result.push(Item {
            label,
            action,
            enabled,
            checked,
            children,
        });
    }
    if result.last().is_some_and(|item| item.label == "-") {
        result.pop();
    }
    result
}

#[derive(Default)]
struct Actions {
    next: u16,
    table: HashMap<u16, Action>,
}

impl Actions {
    fn record(&mut self, action: Action) -> Option<u16> {
        if self.table.len() >= usize::from(u16::MAX) {
            return None;
        }
        loop {
            self.next = self.next.wrapping_add(1).max(1);
            if let std::collections::hash_map::Entry::Vacant(slot) = self.table.entry(self.next) {
                slot.insert(action);
                return Some(self.next);
            }
        }
    }
}

struct OwnedMenu(HMENU);

impl OwnedMenu {
    fn new(popup: bool, brush: HBRUSH) -> Option<Self> {
        // SAFETY: These calls return a new owned menu or null.
        let menu = unsafe {
            if popup {
                CreatePopupMenu()
            } else {
                CreateMenu()
            }
        };
        if menu.is_null() {
            return None;
        }
        // SAFETY: MENUINFO is plain data; all-zero is a valid starting value
        // before the fields below are filled in.
        let mut info: MENUINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MENUINFO>() as u32;
        info.fMask = MIM_BACKGROUND;
        info.hbrBack = brush;
        // SAFETY: The menu is live and the brush outlives it (see `Skin`).
        unsafe { SetMenuInfo(menu, &info) };
        Some(Self(menu))
    }
}

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        // SAFETY: Owner of this menu and all still-attached children.
        unsafe { DestroyMenu(self.0) };
    }
}

/// Size, radius and colors identify one rendered highlight.
type PillKey = (i32, i32, i32, Rgb, Rgb);

/// The GDI objects one menu tree draws with. Declared after the menu it
/// paints, so the menu is destroyed before its brush.
pub(super) struct Skin {
    palette: MenuPalette,
    brush: HBRUSH,
    font: HFONT,
    owns_font: bool,
    dpi: u32,
    /// Rounded highlights, rendered once per size and color pair.
    pills: RefCell<HashMap<PillKey, Pill>>,
}

impl Skin {
    fn new(dark: bool, background: Option<[f32; 4]>, accent: Option<[f32; 4]>, dpi: u32) -> Self {
        // A theme accent keeps menu highlights the same hue as every other selection in
        // the app; the registry accent applies only while the window has no theme color.
        let accent = accent.or_else(super::accent_color).map(|color| {
            [color[0], color[1], color[2]].map(|value| (value.clamp(0., 1.) * 255.).round() as u8)
        });
        let palette = menu_skin::menu_palette(dark, background, accent);
        // SAFETY: A solid brush is a plain GDI object owned by this skin.
        let brush = unsafe { CreateSolidBrush(colorref(palette.background)) };
        // SAFETY: NONCLIENTMETRICSW is plain data; zeroed is valid until the
        // system call fills it.
        let mut metrics: NONCLIENTMETRICSW = unsafe { zeroed() };
        metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
        // SAFETY: The buffer is a NONCLIENTMETRICSW of the size passed in.
        let font = unsafe {
            if SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
                0,
                dpi,
            ) != 0
            {
                CreateFontIndirectW(&metrics.lfMenuFont)
            } else {
                null_mut()
            }
        };
        let (font, owns_font) = if font.is_null() {
            // SAFETY: Stock objects are never deleted.
            (unsafe { GetStockObject(DEFAULT_GUI_FONT) }, false)
        } else {
            (font, true)
        };
        Self {
            palette,
            brush,
            font,
            owns_font,
            dpi,
            pills: RefCell::new(HashMap::new()),
        }
    }

    /// Fills `rect` with the menu background. The brush was created with the
    /// skin, so clearing a row costs no GDI object at all.
    ///
    /// # Safety
    /// `hdc` is a live DC that `rect` lies inside.
    unsafe fn fill_background(&self, hdc: HDC, rect: &RECT) {
        if self.brush.is_null() {
            return;
        }
        // SAFETY: The brush belongs to this skin, which outlives every menu
        // that paints with it.
        unsafe {
            FillRect(hdc, rect, self.brush);
        }
    }

    /// Fills `rect` with a rounded, antialiased highlight. The bitmap is built
    /// once per size and color pair, so moving the highlight between rows costs
    /// one blit and never touches the frame loop.
    ///
    /// # Safety
    /// `hdc` is a live DC that `rect` lies inside.
    unsafe fn fill_pill(&self, hdc: HDC, rect: &RECT, radius: i32, color: Rgb) {
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if width <= 0 || height <= 0 {
            return;
        }
        let key = (width, height, radius, color, self.palette.background);
        // Painting is single-threaded; a reentrant paint would fall back to a
        // plain rectangle instead of panicking on the borrow.
        let Ok(mut pills) = self.pills.try_borrow_mut() else {
            return;
        };
        let pill = pills
            .entry(key)
            .or_insert_with(|| Pill::new(width, height, radius, color, self.palette.background));
        if pill.dc.is_null() || pill.bitmap.is_null() {
            // SAFETY: The caller guarantees the DC is live for `rect`.
            unsafe { fill(hdc, rect, color) };
            return;
        }
        // SAFETY: Both DCs belong to this thread and the bitmap is exactly
        // item-sized and top-down, so the blit covers `rect` only.
        unsafe {
            BitBlt(
                hdc, rect.left, rect.top, width, height, pill.dc, 0, 0, SRCCOPY,
            );
        }
    }
}

impl Drop for Skin {
    fn drop(&mut self) {
        // RefCell holds nothing during drop; the pills free their own GDI
        // objects.
        self.pills.get_mut().clear();
        // SAFETY: Both objects were created for this skin and are no longer
        // selected into a DC or referenced by a live menu.
        unsafe {
            if !self.brush.is_null() {
                DeleteObject(self.brush);
            }
            if self.owns_font {
                DeleteObject(self.font);
            }
        }
    }
}

/// One rendered highlight: an opaque top-down bitmap that already contains the
/// menu background, so drawing it needs no alpha blending.
struct Pill {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl Pill {
    fn new(width: i32, height: i32, radius: i32, foreground: Rgb, background: Rgb) -> Self {
        // SAFETY: BITMAPINFO is plain data; all-zero is a valid starting value
        // before the fields below are filled in.
        let mut info: BITMAPINFO = unsafe { zeroed() };
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        // Negative height makes the rows top-down, so no rows are flipped.
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut core::ffi::c_void = null_mut();
        // SAFETY: The header describes the buffer the call allocates; the
        // returned bitmap owns it until this pill is dropped.
        let bitmap = unsafe {
            CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
        };
        if !bitmap.is_null() && !bits.is_null() {
            // SAFETY: CreateDIBSection returns exactly `width * height` BGRA
            // pixels, and nothing else writes them while they are filled.
            let pixels = unsafe {
                std::slice::from_raw_parts_mut(bits.cast::<u8>(), (width * height * 4) as usize)
            };
            paint_pill(pixels, width, height, radius, foreground, background);
        }
        // SAFETY: A fresh memory DC, or null; the bitmap is only selected in
        // when both objects exist.
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        let previous = if dc.is_null() || bitmap.is_null() {
            null_mut()
        } else {
            // SAFETY: The DC and bitmap are live and compatible.
            unsafe { SelectObject(dc, bitmap) }
        };
        Self {
            dc,
            bitmap,
            previous,
        }
    }
}

impl Drop for Pill {
    fn drop(&mut self) {
        // SAFETY: Every object here was created for this pill; the bitmap is
        // deselected before either is deleted.
        unsafe {
            if !self.dc.is_null() {
                if !self.previous.is_null() {
                    SelectObject(self.dc, self.previous);
                }
                DeleteDC(self.dc);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}

/// Paints a rounded rectangle into a BGRA buffer with 4×4 supersampling, so the
/// corners blend against the menu background instead of stepping.
fn paint_pill(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    radius: i32,
    foreground: Rgb,
    background: Rgb,
) {
    const SAMPLES: i32 = 4;
    let (w, h) = (width as f32, height as f32);
    let radius = menu_skin::clamp_radius(width, height, radius) as f32;
    let per_axis = SAMPLES as f32;
    let total = (SAMPLES * SAMPLES) as f32;
    for y in 0..height {
        for x in 0..width {
            let mut inside = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) / per_axis;
                    let py = y as f32 + (sy as f32 + 0.5) / per_axis;
                    if in_rounded(px, py, w, h, radius) {
                        inside += 1;
                    }
                }
            }
            let coverage = inside as f32 / total;
            let [r, g, b] = menu_skin::mix(foreground, background, coverage);
            let at = ((y * width + x) * 4) as usize;
            pixels[at] = b;
            pixels[at + 1] = g;
            pixels[at + 2] = r;
            pixels[at + 3] = 0xff;
        }
    }
}

fn in_rounded(x: f32, y: f32, width: f32, height: f32, radius: f32) -> bool {
    // `radius` is already clamped to half the shorter side, so both bounds hold.
    let cx = x.clamp(radius, width - radius);
    let cy = y.clamp(radius, height - radius);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= radius * radius
}

fn colorref([r, g, b]: Rgb) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bar,
    Item { submenu: bool },
    Separator,
}

/// What one owner-drawn item shows. Its key is the item's `dwItemData`.
#[derive(Debug)]
struct Look {
    text: Vec<u16>,
    shortcut: Vec<u16>,
    kind: Kind,
}

impl Look {
    fn new(label: &str, kind: Kind) -> Self {
        let (text, shortcut) = menu_skin::split_label(label);
        Self {
            text: wide(text),
            shortcut: wide(shortcut),
            kind,
        }
    }
}

#[derive(Default)]
struct Looks {
    table: HashMap<usize, Look>,
}

impl Looks {
    fn add(&mut self, look: Look) -> usize {
        // Keys are unique across menu bars and context menus on this thread.
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        self.table.insert(key, look);
        key
    }
}

/// Appends an owner-drawn item that still carries its label (mnemonics, UIA).
fn insert(
    menu: HMENU,
    label: &str,
    kind: Kind,
    id: u32,
    state: MENU_ITEM_STATE,
    submenu: HMENU,
    key: usize,
) -> bool {
    let mut text = wide(label);
    // SAFETY: MENUITEMINFOW is plain data; all-zero is a valid starting value
    // before the fields below are filled in.
    let mut info: MENUITEMINFOW = unsafe { zeroed() };
    info.cbSize = size_of::<MENUITEMINFOW>() as u32;
    info.fMask = MIIM_FTYPE | MIIM_ID | MIIM_STATE | MIIM_DATA;
    info.fType = MFT_OWNERDRAW;
    info.fState = state;
    info.wID = id;
    info.dwItemData = key;
    if kind == Kind::Separator {
        info.fType |= MFT_SEPARATOR;
    } else {
        info.fMask |= MIIM_STRING;
        info.dwTypeData = text.as_mut_ptr();
        info.cch = (text.len() - 1) as u32;
    }
    if !submenu.is_null() {
        info.fMask |= MIIM_SUBMENU;
        info.hSubMenu = submenu;
    }
    // SAFETY: menu is live; InsertMenuItemW copies the caption, and on success
    // the parent owns the submenu.
    unsafe {
        let count = GetMenuItemCount(menu).max(0) as u32;
        InsertMenuItemW(menu, count, 1, &info) != 0
    }
}

struct Build<'a> {
    actions: &'a mut Actions,
    looks: &'a mut Looks,
    brush: HBRUSH,
}

fn populate(
    menu: HMENU,
    items: Vec<Item>,
    build: &mut Build<'_>,
    ids: &mut Vec<u16>,
    keys: &mut Vec<usize>,
) {
    for item in items {
        if item.label == "-" {
            let key = build.looks.add(Look::new("", Kind::Separator));
            if insert(menu, "", Kind::Separator, 0, MFS_ENABLED, null_mut(), key) {
                keys.push(key);
            } else {
                build.looks.table.remove(&key);
            }
        } else if !item.children.is_empty() {
            let Some(popup) = OwnedMenu::new(true, build.brush) else {
                continue;
            };
            let kind = Kind::Item { submenu: true };
            let key = build.looks.add(Look::new(&item.label, kind));
            if insert(menu, &item.label, kind, 0, MFS_ENABLED, popup.0, key) {
                keys.push(key);
                let child = popup.0;
                std::mem::forget(popup);
                populate(child, item.children, build, ids, keys);
            } else {
                build.looks.table.remove(&key);
            }
        } else if let Some(id) = item.action.and_then(|action| build.actions.record(action)) {
            let kind = Kind::Item { submenu: false };
            let key = build.looks.add(Look::new(&item.label, kind));
            let state = if item.enabled {
                MFS_ENABLED
            } else {
                MFS_GRAYED
            } | if item.checked { MFS_CHECKED } else { 0 };
            if insert(
                menu,
                &item.label,
                kind,
                u32::from(id),
                state,
                null_mut(),
                key,
            ) {
                ids.push(id);
                keys.push(key);
            } else {
                build.actions.table.remove(&id);
                build.looks.table.remove(&key);
            }
        }
    }
}

struct Popup {
    native: HMENU,
    entries: Vec<MenuEntry>,
    ids: Vec<u16>,
    keys: Vec<usize>,
}

pub(super) struct MenuBar {
    root: OwnedMenu,
    skin: Skin,
    access_keys: Vec<u16>,
    popups: Vec<Popup>,
    actions: Actions,
    looks: Looks,
}

/// A context menu's looks and skin while it is being tracked.
pub(super) struct ContextMenu {
    looks: Looks,
    skin: Skin,
}

impl MenuBar {
    pub(super) fn handle(&self) -> HMENU {
        self.root.0
    }

    fn new(entries: &[MenuEntry], app: &dyn AppHandler, skin: Skin) -> Option<Self> {
        let mut menu = Self {
            root: OwnedMenu::new(false, skin.brush)?,
            skin,
            access_keys: Vec::new(),
            popups: Vec::new(),
            actions: Actions::default(),
            looks: Looks::default(),
        };
        let brush = menu.skin.brush;
        let mut mnemonics: Vec<_> = entries
            .iter()
            .filter_map(|entry| entry.mnemonic.map(|letter| letter.to_ascii_lowercase()))
            .collect();
        for entry in entries {
            if entry.children.is_empty() {
                continue;
            }
            let mnemonic = entry.mnemonic.or_else(|| {
                let letter = entry.caption.chars().find(|ch| {
                    ch.is_ascii_alphabetic() && !mnemonics.contains(&ch.to_ascii_lowercase())
                })?;
                mnemonics.push(letter.to_ascii_lowercase());
                Some(letter)
            });
            let title = label(&entry.caption, mnemonic);
            let Some(popup) = OwnedMenu::new(true, brush) else {
                continue;
            };
            let key = menu.looks.add(Look::new(&title, Kind::Bar));
            let native = popup.0;
            if !insert(menu.root.0, &title, Kind::Bar, 0, MFS_ENABLED, native, key) {
                menu.looks.table.remove(&key);
                continue;
            }
            std::mem::forget(popup);
            if let Some(key) = mnemonic.filter(char::is_ascii_alphanumeric) {
                menu.access_keys.push(key.to_ascii_uppercase() as u16);
            }
            let (mut ids, mut keys) = (Vec::new(), Vec::new());
            populate(
                native,
                model(app, &entry.children),
                &mut Build {
                    actions: &mut menu.actions,
                    looks: &mut menu.looks,
                    brush,
                },
                &mut ids,
                &mut keys,
            );
            menu.popups.push(Popup {
                native,
                entries: entry.children.clone(),
                ids,
                keys,
            });
        }
        Some(menu)
    }

    fn refresh(&mut self, popup: HMENU, app: &dyn AppHandler) {
        let Some(branch) = self.popups.iter_mut().find(|branch| branch.native == popup) else {
            return;
        };
        let items = model(app, &branch.entries);
        // SAFETY: This is the top-level popup being initialized, not the menu bar.
        // DeleteMenu also destroys each removed child popup. Refilling the same
        // HMENU preserves the one that the native menu tracker is about to open.
        unsafe {
            let count = GetMenuItemCount(popup);
            for _ in 0..count {
                if DeleteMenu(popup, 0, MF_BYPOSITION) == 0 {
                    return;
                }
            }
        }
        for id in branch.ids.drain(..) {
            self.actions.table.remove(&id);
        }
        for key in branch.keys.drain(..) {
            self.looks.table.remove(&key);
        }
        populate(
            popup,
            items,
            &mut Build {
                actions: &mut self.actions,
                looks: &mut self.looks,
                brush: self.skin.brush,
            },
            &mut branch.ids,
            &mut branch.keys,
        );
    }
}

impl Host {
    pub(super) fn menu_access_key(&self, vk: u16) -> bool {
        self.fullscreen.get().is_none()
            && self.menu.try_borrow().ok().is_some_and(|menu| {
                menu.as_ref()
                    .is_some_and(|menu| menu.access_keys.contains(&vk))
            })
    }

    pub(super) fn update_menu_bar(&self) {
        if self.menu_tracking.get() || !self.menu_dirty.get() || self.closing.get() {
            return;
        }
        let Ok(slot) = self.app.try_borrow() else {
            return;
        };
        let Some(app) = slot.as_deref() else { return };
        let entries = self.menu_entries.borrow();
        let next = if entries.is_empty() {
            None
        } else {
            MenuBar::new(&entries, app, self.menu_skin())
        };
        drop(entries);
        drop(slot);
        self.menu_dirty.set(false);
        let hwnd = self.hwnd.get();
        let menu = next.as_ref().map_or(null_mut(), MenuBar::handle);
        // Attaching the bar measures its owner-drawn items, so it is current first.
        let previous = self.menu.replace(next);
        if self.fullscreen.get().is_none() {
            // SAFETY: The HWND and new menu are live. The old menu is dropped
            // only after it is no longer attached to the HWND.
            if unsafe { SetMenu(hwnd, menu) } == 0 {
                drop(self.menu.replace(previous));
                return;
            }
        }
        drop(previous);
        // SAFETY: Redraw the menu of our live window; this may cause a client resize.
        unsafe { DrawMenuBar(hwnd) };
        self.sync_geometry(true);
    }

    pub(super) fn refresh_popup(&self, popup: HMENU) {
        if let Ok(slot) = self.app.try_borrow()
            && let Some(app) = slot.as_deref()
            && let Ok(mut menu) = self.menu.try_borrow_mut()
            && let Some(menu) = menu.as_mut()
        {
            menu.refresh(popup, app);
        }
    }

    pub(super) fn menu_action(&self, id: u16) -> Option<Action> {
        self.menu
            .try_borrow()
            .ok()?
            .as_ref()?
            .actions
            .table
            .get(&id)
            .cloned()
    }

    pub(super) fn run_menu_action(
        &self,
        app: &mut dyn AppHandler,
        window: &WindowHandle,
        action: Action,
    ) {
        match action {
            Action::Named(command) => {
                if app.command_visible(&command.name, &command.args)
                    && app.command_enabled(&command.name, &command.args)
                {
                    app.on_named_command(window, &command.name, &command.args);
                }
            }
            Action::Minimize => window.minimize(),
            Action::Zoom => window.zoom(),
            Action::Quit => window.request_app_quit(),
            Action::BringAll => {
                if let Some(runtime) = self.runtime.upgrade() {
                    let windows = runtime.windows.borrow().clone();
                    for host in windows.iter().filter(|host| !host.closing.get()) {
                        // SAFETY: hwnd belongs to this runtime; do not steal focus
                        // repeatedly while bringing the other editor windows forward.
                        unsafe {
                            SetWindowPos(
                                host.hwnd.get(),
                                HWND_TOP,
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            )
                        };
                    }
                    window.focus();
                }
            }
        }
        window.request_frame();
    }

    pub(super) fn track_pending_popup(&self) {
        let busy =
            self.menu_tracking.get() || self.pressed.get() != 0 || self.app.try_borrow().is_err();
        let request = self.context.borrow_mut().take_if_idle(busy);
        let Some((entries, at)) = request else { return };
        let items = self
            .app
            .borrow()
            .as_deref()
            .map(|app| model(app, &entries))
            .unwrap_or_default();
        if items.is_empty() {
            return;
        }
        let skin = self.menu_skin();
        let Some(popup) = OwnedMenu::new(true, skin.brush) else {
            return;
        };
        let (mut actions, mut looks) = (Actions::default(), Looks::default());
        populate(
            popup.0,
            items,
            &mut Build {
                actions: &mut actions,
                looks: &mut looks,
                brush: skin.brush,
            },
            &mut Vec::new(),
            &mut Vec::new(),
        );
        self.context_menu.replace(Some(ContextMenu { looks, skin }));
        let hwnd = self.hwnd.get();
        // SAFETY: Both handles remain live during the modal call. No app or menu
        // state is borrowed across tracking; the popup owns its action snapshot.
        let id = unsafe {
            TrackPopupMenuEx(
                popup.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                hwnd,
                null(),
            )
        };
        drop(popup);
        self.context_menu.replace(None);
        if let Some(action) = u16::try_from(id)
            .ok()
            .and_then(|id| actions.table.remove(&id))
        {
            self.enqueue(Event::Named(action));
        }
    }
}

impl Host {
    /// Menus take the title bar's colors: the theme's title-bar background, or
    /// the system's light or dark menu color without one. Highlights take the
    /// window's theme accent before any system accent.
    fn menu_skin(&self) -> Skin {
        let (appearance, background, accent) = self.title_theme.get();
        let dark = appearance.unwrap_or(self.appearance.get()) == Appearance::Dark;
        Skin::new(dark, background, accent, self.dpi.get())
    }

    fn with_look<R>(&self, key: usize, f: impl FnOnce(&Look, &Skin) -> R) -> Option<R> {
        if let Ok(context) = self.context_menu.try_borrow()
            && let Some(context) = context.as_ref()
            && let Some(look) = context.looks.table.get(&key)
        {
            return Some(f(look, &context.skin));
        }
        let menu = self.menu.try_borrow().ok()?;
        let menu = menu.as_ref()?;
        let look = menu.looks.table.get(&key)?;
        Some(f(look, &menu.skin))
    }

    pub(super) fn measure_menu_item(&self, hwnd: HWND, item: &mut MEASUREITEMSTRUCT) {
        let size = self.with_look(item.itemData, |look, skin| {
            let dpi = skin.dpi;
            if look.kind == Kind::Separator {
                return (1, menu_skin::separator_height(dpi));
            }
            // SAFETY: A screen-compatible DC for this window, released below;
            // the skin's font is restored before release.
            let (text, shortcut) = unsafe {
                let hdc = GetDC(hwnd);
                if hdc.is_null() {
                    return (1, 1);
                }
                let old = SelectObject(hdc, skin.font);
                let text = extent(hdc, &look.text, 0);
                let shortcut = if look.shortcut.len() > 1 {
                    extent(hdc, &look.shortcut, DT_NOPREFIX).0
                } else {
                    0
                };
                SelectObject(hdc, old);
                ReleaseDC(hwnd, hdc);
                (text, shortcut)
            };
            match look.kind {
                Kind::Bar => {
                    // SAFETY: Pure metric query for the window's DPI.
                    let bar = unsafe { GetSystemMetricsForDpi(SM_CYMENU, dpi) };
                    menu_skin::bar_item_size(text, bar, dpi)
                }
                _ => menu_skin::popup_item_size(text, shortcut, dpi),
            }
        });
        if let Some((width, height)) = size {
            item.itemWidth = width.max(1) as u32;
            item.itemHeight = height.max(1) as u32;
        }
    }

    pub(super) fn draw_menu_item(&self, item: &DRAWITEMSTRUCT) {
        // SAFETY: The DC and rectangle come from WM_DRAWITEM for this item and
        // are valid until the message returns.
        self.with_look(item.itemData, |look, skin| unsafe {
            paint(item, look, skin)
        });
    }

    /// Windows draws a light line between the menu bar and the client area
    /// that the menu background does not cover; paint it in the bar's color.
    pub(super) fn paint_menu_bar_edge(&self, hwnd: HWND) {
        if self.fullscreen.get().is_some() {
            return;
        }
        let Ok(menu) = self.menu.try_borrow() else {
            return;
        };
        let Some(menu) = menu.as_ref() else {
            return;
        };
        // SAFETY: Window geometry queries and a window DC for this HWND,
        // released before returning.
        unsafe {
            if GetMenu(hwnd).is_null() {
                return;
            }
            let mut client: RECT = zeroed();
            let mut frame: RECT = zeroed();
            let mut origin = POINT { x: 0, y: 0 };
            if GetClientRect(hwnd, &mut client) == 0
                || GetWindowRect(hwnd, &mut frame) == 0
                || ClientToScreen(hwnd, &mut origin) == 0
            {
                return;
            }
            let left = origin.x - frame.left;
            let top = origin.y - frame.top;
            let line = RECT {
                left,
                top: top - 1,
                right: left + client.right,
                bottom: top,
            };
            let hdc = GetWindowDC(hwnd);
            if hdc.is_null() {
                return;
            }
            FillRect(hdc, &line, menu.skin.brush);
            ReleaseDC(hwnd, hdc);
        }
    }
}

/// # Safety
/// `hdc` is a live DC; `text` is NUL-terminated.
unsafe fn extent(hdc: HDC, text: &[u16], flags: u32) -> (i32, i32) {
    // SAFETY: RECT is plain data; DrawTextW writes the measured size into it.
    let mut rect: RECT = unsafe { zeroed() };
    // SAFETY: DT_CALCRECT only measures into the local rectangle.
    unsafe {
        DrawTextW(
            hdc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | flags,
        )
    };
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// The rounded highlight inside an item: inset on every side, with a radius
/// that never exceeds half of its shorter side.
fn highlight(item: &RECT, inset_x: i32, inset_y: i32, radius: i32) -> (RECT, i32) {
    let area = menu_skin::inset_rect(
        item.left,
        item.top,
        item.right,
        item.bottom,
        inset_x,
        inset_y,
    );
    let rect = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    let radius = menu_skin::clamp_radius(area.width(), area.height(), radius);
    (rect, radius)
}

/// Fills `rect` with any color, at the cost of a temporary brush per call. The
/// menu background goes through `Skin::fill_background` instead, so only the
/// separator line and a failed pill blit pay for a brush.
///
/// # Safety
/// `hdc` is a live DC.
unsafe fn fill(hdc: HDC, rect: &RECT, color: Rgb) {
    // SAFETY: A temporary brush, deleted after use.
    unsafe {
        let brush = CreateSolidBrush(colorref(color));
        FillRect(hdc, rect, brush);
        DeleteObject(brush);
    }
}

/// # Safety
/// `hdc` is a live DC; `text` is NUL-terminated.
unsafe fn label_text(hdc: HDC, font: HFONT, text: &[u16], mut rect: RECT, color: Rgb, flags: u32) {
    // SAFETY: The previous font and text color are restored after drawing.
    unsafe {
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        let previous = SetTextColor(hdc, colorref(color));
        DrawTextW(
            hdc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | flags,
        );
        SetTextColor(hdc, previous);
        SelectObject(hdc, old);
    }
}

/// # Safety
/// `hdc` is a live DC.
unsafe fn stroke(hdc: HDC, points: &[POINT], color: Rgb, width: i32) {
    // SAFETY: A temporary pen, deselected and deleted after use.
    unsafe {
        let pen = CreatePen(PS_SOLID, width.max(1), colorref(color));
        let old = SelectObject(hdc, pen);
        Polyline(hdc, points.as_ptr(), points.len() as i32);
        SelectObject(hdc, old);
        DeleteObject(pen);
    }
}

/// # Safety
/// `item` comes from WM_DRAWITEM and its DC is valid for the call.
unsafe fn paint(item: &DRAWITEMSTRUCT, look: &Look, skin: &Skin) {
    let (hdc, rect, state, dpi) = (item.hDC, item.rcItem, item.itemState, skin.dpi);
    let palette = &skin.palette;
    let px = |value| menu_skin::px(value, dpi);
    let prefix = if state & ODS_NOACCEL != 0 {
        DT_HIDEPREFIX
    } else {
        0
    };
    // SAFETY: All drawing targets the item's DC inside its rectangle.
    unsafe {
        match look.kind {
            Kind::Separator => {
                skin.fill_background(hdc, &rect);
                let y = (rect.top + rect.bottom) / 2;
                let inset = menu_skin::separator_inset(dpi);
                let line = RECT {
                    left: rect.left + inset,
                    top: y,
                    right: rect.right - inset,
                    bottom: y + px(1).max(1),
                };
                fill(hdc, &line, palette.separator);
            }
            Kind::Bar => {
                let hot = state & (ODS_HOTLIGHT | ODS_SELECTED) != 0;
                skin.fill_background(hdc, &rect);
                if hot {
                    let (pill, radius) = highlight(
                        &rect,
                        menu_skin::bar_inset_x(dpi),
                        menu_skin::bar_inset_y(dpi),
                        menu_skin::highlight_radius(dpi),
                    );
                    skin.fill_pill(hdc, &pill, radius, palette.bar_hot);
                }
                let color = if state & ODS_INACTIVE != 0 {
                    palette.disabled
                } else {
                    palette.text
                };
                label_text(hdc, skin.font, &look.text, rect, color, DT_CENTER | prefix);
            }
            Kind::Item { submenu } => {
                let disabled = state & (ODS_GRAYED | ODS_DISABLED) != 0;
                let selected = state & ODS_SELECTED != 0;
                // An inactive window dims its highlight instead of coloring it.
                let emphasized = selected && state & ODS_INACTIVE == 0;
                skin.fill_background(hdc, &rect);
                if selected {
                    let (pill, radius) = highlight(
                        &rect,
                        menu_skin::popup_inset_x(dpi),
                        menu_skin::popup_inset_y(dpi),
                        menu_skin::highlight_radius(dpi),
                    );
                    skin.fill_pill(
                        hdc,
                        &pill,
                        radius,
                        if emphasized {
                            palette.selection
                        } else {
                            palette.inactive_hot
                        },
                    );
                }
                // The highlight is a wash of the accent over the background, not
                // the accent itself, so the label, check mark and arrow keep the
                // menu's own text color on every theme.
                let color = if disabled {
                    palette.disabled
                } else {
                    palette.text
                };
                let check = menu_skin::check_column(dpi);
                let arrow = menu_skin::arrow_column(dpi);
                let middle = (rect.top + rect.bottom) / 2;
                if state & ODS_CHECKED != 0 {
                    let x = rect.left + check / 2;
                    let size = px(5);
                    stroke(
                        hdc,
                        &[
                            POINT {
                                x: x - size,
                                y: middle,
                            },
                            POINT {
                                x: x - size / 3,
                                y: middle + size * 2 / 3,
                            },
                            POINT {
                                x: x + size,
                                y: middle - size * 2 / 3,
                            },
                        ],
                        color,
                        px(2),
                    );
                }
                let body = RECT {
                    left: rect.left + check,
                    right: rect.right - arrow,
                    ..rect
                };
                label_text(hdc, skin.font, &look.text, body, color, DT_LEFT | prefix);
                if look.shortcut.len() > 1 {
                    label_text(
                        hdc,
                        skin.font,
                        &look.shortcut,
                        body,
                        color,
                        DT_RIGHT | DT_NOPREFIX,
                    );
                }
                if submenu {
                    let x = rect.right - arrow / 2;
                    let size = px(4);
                    stroke(
                        hdc,
                        &[
                            POINT {
                                x: x - size / 2,
                                y: middle - size,
                            },
                            POINT {
                                x: x + size / 2,
                                y: middle,
                            },
                            POINT {
                                x: x - size / 2,
                                y: middle + size,
                            },
                        ],
                        color,
                        px(1),
                    );
                }
                // Keep the system's own submenu arrow from drawing over the item.
                ExcludeClipRect(hdc, rect.left, rect.top, rect.right, rect.bottom);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameContext;

    struct TestApp;
    impl AppHandler for TestApp {
        fn on_frame(&mut self, _: &mut FrameContext<'_>) -> Result<(), String> {
            Ok(())
        }
        fn command_enabled(&self, name: &str, _: &str) -> bool {
            name != "copy"
        }
        fn command_visible(&self, name: &str, _: &str) -> bool {
            name != "hidden"
        }
        fn command_checked(&self, name: &str, _: &str) -> bool {
            name == "copy"
        }
    }

    #[test]
    fn menu_preserves_args_labels_and_validation() {
        let sep = MenuEntry {
            caption: "-".into(),
            ..Default::default()
        };
        let items = model(
            &TestApp,
            &[
                sep.clone(),
                MenuEntry {
                    caption: "Copy & Keep".into(),
                    command: Some("copy".into()),
                    args: r#"{"x":3}"#.into(),
                    shortcut: Some("super+shift+c".into()),
                    ..Default::default()
                },
                MenuEntry {
                    caption: "Hidden".into(),
                    command: Some("hidden".into()),
                    ..Default::default()
                },
                MenuEntry {
                    caption: "Zoom".into(),
                    command: Some("native_zoom".into()),
                    ..Default::default()
                },
                sep,
            ],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].label, "Copy && Keep\tCtrl+Shift+C");
        assert!(!items[0].enabled && items[0].checked);
        assert_eq!(
            items[0].action,
            Some(Action::Named(MenuCommand {
                name: "copy".into(),
                args: r#"{"x":3}"#.into()
            }))
        );
        assert_eq!(items[1].action, Some(Action::Zoom));
        assert_eq!(accelerator("control+super+pageup"), "Ctrl+PgUp");
        assert_eq!(label("Find", Some('I')), "F&ind");
        assert_eq!(label("查找", Some('I')), "查找 (&I)");
        assert_eq!(label("Copy & Keep", Some('K')), "Copy && &Keep");
    }
}
