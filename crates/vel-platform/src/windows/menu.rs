//! Per-window HMENU trees. Only snapshot app state before entering a native
//! tracking loop, and copy the command payload before queuing it.
//!
//! Every item is owner-drawn in the colors of the window's title bar, because
//! Win32 has no dark menu bar. Items keep their text so that mnemonics,
//! keyboard navigation and UI Automation names still come from the system.
use super::{Host, WindowHandle, menu_window, wide};
use crate::{
    AppHandler, Appearance, MenuEntry, Modifiers,
    menu_skin::{self, MenuPalette, Rgb},
    menu_view::{self, Row},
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
        Polyline, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, ReleaseDC, SRCCOPY, SelectObject,
        SetBkMode, SetTextColor, TRANSPARENT,
    },
    UI::{
        Controls::{
            DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODA_DRAWENTIRE, ODS_CHECKED, ODS_DISABLED,
            ODS_GRAYED, ODS_HOTLIGHT, ODS_INACTIVE, ODS_NOACCEL, ODS_SELECTED, ODT_MENU,
        },
        HiDpi::{GetSystemMetricsForDpi, SystemParametersInfoForDpi},
        Input::KeyboardAndMouse::{
            TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_F10,
            VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_UP,
        },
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

/// One resolved menu item: the row a popup shows, plus the command behind it.
/// The two are split because the view must not see the payload, and because the
/// caption is split into text, mnemonic and shortcut once, here, instead of
/// being re-parsed from a fused label by whoever draws it.
#[derive(Debug, PartialEq, Eq)]
struct Item {
    text: String,
    shortcut: String,
    mnemonic: Option<char>,
    kind: menu_view::Kind,
    enabled: bool,
    checked: bool,
    action: Option<Action>,
    children: Vec<Item>,
}

impl Item {
    fn row(&self) -> Row {
        Row {
            text: self.text.clone(),
            shortcut: self.shortcut.clone(),
            mnemonic: self.mnemonic,
            kind: self.kind,
            enabled: self.enabled,
            checked: self.checked,
            children: self.children.iter().map(Item::row).collect(),
        }
    }
}

/// The rows a self-drawn popup navigates and draws from.
#[cfg_attr(not(test), allow(dead_code))] // The popup that reads them arrives with its window.
fn rows(items: &[Item]) -> Vec<Row> {
    items.iter().map(Item::row).collect()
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

/// The label Win32 stores for an item: the caption with its access key marked,
/// then a tab and the shortcut. The tab is what the owner-drawn bar and menus
/// split on when they paint, and what UI Automation reads as the accelerator, so
/// the HMENU stays a faithful projection of the model even though the model
/// itself keeps the three parts apart.
fn native_label(text: &str, mnemonic: Option<char>, shortcut: &str) -> String {
    let mut label = label(text, mnemonic);
    if !shortcut.is_empty() {
        label.push('\t');
        label.push_str(shortcut);
    }
    label
}

fn model(app: &dyn AppHandler, entries: &[MenuEntry]) -> Vec<Item> {
    let mut result = Vec::<Item>::new();
    for entry in entries {
        if entry.caption == "-" {
            if result
                .last()
                .is_some_and(|item| item.kind != menu_view::Kind::Separator)
            {
                result.push(Item {
                    text: "-".into(),
                    shortcut: String::new(),
                    mnemonic: None,
                    kind: menu_view::Kind::Separator,
                    enabled: false,
                    checked: false,
                    action: None,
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
        result.push(Item {
            // The caption keeps its literal ampersands. Only the native
            // projection doubles them into DrawTextW's prefix syntax, and only
            // there does the mnemonic become a marker inside the string.
            text: caption.replace(['\t', '\n', '\r'], " "),
            shortcut: entry
                .shortcut
                .as_deref()
                .map(accelerator)
                .or_else(|| entry.shortcut_hint.as_deref().map(key_hint))
                .unwrap_or_default(),
            // An access key the native label cannot mark is not a mnemonic
            // anyone can type: `label` ignores those too.
            mnemonic: entry.mnemonic.filter(char::is_ascii_alphanumeric),
            kind: if children.is_empty() {
                menu_view::Kind::Item
            } else {
                menu_view::Kind::Submenu
            },
            enabled,
            checked,
            action,
            children,
        });
    }
    if result
        .last()
        .is_some_and(|item| item.kind == menu_view::Kind::Separator)
    {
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
    pub(super) fn new(
        dark: bool,
        background: Option<[f32; 4]>,
        accent: Option<[f32; 4]>,
        dpi: u32,
    ) -> Self {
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
    pub(super) unsafe fn fill_background(&self, hdc: HDC, rect: &RECT) {
        if self.brush.is_null() {
            return;
        }
        // SAFETY: The brush belongs to this skin, which outlives every menu
        // that paints with it.
        unsafe {
            FillRect(hdc, rect, self.brush);
        }
    }

    /// The colors every row of this skin is drawn in.
    pub(super) fn palette(&self) -> MenuPalette {
        self.palette
    }

    /// The display scale this skin, its font and its metrics were built for.
    pub(super) fn dpi(&self) -> u32 {
        self.dpi
    }

    /// Fills `rect` with a rounded, antialiased highlight. The bitmap is built
    /// once per size and color pair, so moving the highlight between rows costs
    /// one blit and never touches the frame loop.
    ///
    /// # Safety
    /// `hdc` is a live DC that `rect` lies inside.
    pub(super) unsafe fn fill_pill(&self, hdc: HDC, rect: &RECT, radius: i32, color: Rgb) {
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

/// Whether a point in a rounded rectangle's own coordinates lies inside it. The
/// self-drawn popup samples its corners with the same test `paint_pill` uses, so
/// a panel's edge and a row highlight bend the same way.
pub(super) fn in_rounded(x: f32, y: f32, width: f32, height: f32, radius: f32) -> bool {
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
    fn new(text: &str, shortcut: &str, kind: Kind) -> Self {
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
        match item.kind {
            menu_view::Kind::Separator => {
                let key = build.looks.add(Look::new("", "", Kind::Separator));
                if insert(menu, "", Kind::Separator, 0, MFS_ENABLED, null_mut(), key) {
                    keys.push(key);
                } else {
                    build.looks.table.remove(&key);
                }
            }
            menu_view::Kind::Submenu => {
                let Some(popup) = OwnedMenu::new(true, build.brush) else {
                    continue;
                };
                // The caption as Win32 wants to see it: the model keeps it plain,
                // so a self-drawn popup can underline the mnemonic itself.
                let text = label(&item.text, item.mnemonic);
                let native = native_label(&item.text, item.mnemonic, &item.shortcut);
                let kind = Kind::Item { submenu: true };
                let key = build.looks.add(Look::new(&text, &item.shortcut, kind));
                if insert(menu, &native, kind, 0, MFS_ENABLED, popup.0, key) {
                    keys.push(key);
                    let child = popup.0;
                    std::mem::forget(popup);
                    populate(child, item.children, build, ids, keys);
                } else {
                    build.looks.table.remove(&key);
                }
            }
            menu_view::Kind::Item => {
                let Some(id) = item.action.and_then(|action| build.actions.record(action)) else {
                    continue;
                };
                let text = label(&item.text, item.mnemonic);
                let native = native_label(&item.text, item.mnemonic, &item.shortcut);
                let kind = Kind::Item { submenu: false };
                let key = build.looks.add(Look::new(&text, &item.shortcut, kind));
                let state = if item.enabled {
                    MFS_ENABLED
                } else {
                    MFS_GRAYED
                } | if item.checked { MFS_CHECKED } else { 0 };
                if insert(menu, &native, kind, u32::from(id), state, null_mut(), key) {
                    ids.push(id);
                    keys.push(key);
                } else {
                    build.actions.table.remove(&id);
                    build.looks.table.remove(&key);
                }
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

/// One item of the menu bar as this window keeps it: the `Look` it paints with,
/// the access key that picks it from the keyboard, and its caption. The caption
/// is never drawn — the bar paints its own label — but it names the item's
/// dropdown window, which is how the desktop harness finds that window from
/// another process.
struct BarItem {
    look: usize,
    key: Option<char>,
    title: String,
}

impl BarItem {
    /// Whether `letter` is this item's access key. Key presses arrive as
    /// virtual-key codes, which are upper case for letters, while an auto-picked
    /// mnemonic keeps whatever case the caption had, so the comparison ignores
    /// case.
    fn matches_key(&self, letter: char) -> bool {
        self.key
            .is_some_and(|key| key.eq_ignore_ascii_case(&letter))
    }
}

pub(super) struct MenuBar {
    root: OwnedMenu,
    skin: Skin,
    /// The bar's items, by their position in the bar's HMENU. They are also
    /// `popups`' items, in the same order: the popup of bar item `i` is
    /// `popups[i]`.
    bar: Vec<BarItem>,
    popups: Vec<Popup>,
    actions: Actions,
    looks: Looks,
}

impl MenuBar {
    pub(super) fn handle(&self) -> HMENU {
        self.root.0
    }

    /// How many items the bar shows.
    fn len(&self) -> usize {
        self.bar.len()
    }

    /// The bar item whose access key is `letter`.
    fn index_for(&self, letter: char) -> Option<usize> {
        self.bar.iter().position(|item| item.matches_key(letter))
    }

    /// The entries bar item `index` was built from, which its dropdown is
    /// modelled from when it opens.
    fn branch(&self, index: usize) -> Option<&[MenuEntry]> {
        self.popups.get(index).map(|popup| popup.entries.as_slice())
    }

    fn new(entries: &[MenuEntry], app: &dyn AppHandler, skin: Skin) -> Option<Self> {
        let mut menu = Self {
            root: OwnedMenu::new(false, skin.brush)?,
            skin,
            bar: Vec::new(),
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
            let key = menu.looks.add(Look::new(&title, "", Kind::Bar));
            let native = popup.0;
            if !insert(menu.root.0, &title, Kind::Bar, 0, MFS_ENABLED, native, key) {
                menu.looks.table.remove(&key);
                continue;
            }
            std::mem::forget(popup);
            menu.bar.push(BarItem {
                look: key,
                // An access key the native label cannot mark is not a mnemonic
                // anyone can type: `label` ignores those too.
                key: mnemonic.filter(char::is_ascii_alphanumeric),
                title: entry.caption.clone(),
            });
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

    /// Refills bar item `index`'s HMENU from the model. The dropdown is drawn by
    /// the popup, so this keeps the projection that the desktop harness reads
    /// (`GetSubMenu`/`GetMenuString`) in step with what the popup shows, and it is
    /// where the model is sampled now that `WM_INITMENUPOPUP` no longer arrives.
    fn refresh(&mut self, index: usize, app: &dyn AppHandler) {
        let Some(branch) = self.popups.get_mut(index) else {
            return;
        };
        let items = model(app, &branch.entries);
        // SAFETY: This is a top-level popup that is not being tracked, so nothing
        // else holds its handle. DeleteMenu also destroys each removed child popup.
        unsafe {
            let count = GetMenuItemCount(branch.native);
            for _ in 0..count {
                if DeleteMenu(branch.native, 0, MF_BYPOSITION) == 0 {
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
            branch.native,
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
        self.fullscreen.get().is_none() && self.bar_index_for_key(vk).is_some()
    }

    /// How many items the menu bar has.
    pub(super) fn bar_count(&self) -> usize {
        self.menu
            .try_borrow()
            .ok()
            .and_then(|menu| menu.as_ref().map(MenuBar::len))
            .unwrap_or(0)
    }

    /// The bar item whose access key is the virtual key `vk`.
    pub(super) fn bar_index_for_key(&self, vk: u16) -> Option<usize> {
        char::from_u32(u32::from(vk)).and_then(|letter| self.bar_index_for_char(letter))
    }

    /// The bar item whose access key is `letter`, which is what `WM_SYSCHAR` and
    /// `SC_KEYMENU` name with a character rather than a virtual key.
    pub(super) fn bar_index_for_char(&self, letter: char) -> Option<usize> {
        self.menu.try_borrow().ok()?.as_ref()?.index_for(letter)
    }

    /// The bar item under the screen point, which is what a click on the bar
    /// band names. The band is the window's non-client area, so the system still
    /// hit-tests it; only the tracking that used to start from there is ours.
    pub(super) fn bar_item_at(&self, point: POINT) -> Option<usize> {
        let hwnd = self.hwnd.get();
        if hwnd.is_null() {
            return None;
        }
        let at = menu_view::Point {
            x: point.x,
            y: point.y,
        };
        (0..self.bar_count())
            .find(|&index| bar_item_rect(hwnd, index).is_some_and(|rect| rect.contains(at)))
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
        // The bar the highlight indexes into is being replaced, so the highlight
        // goes with it. A menu is never open here: tracking blocks this.
        self.bar_hot.set(None);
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

    pub(super) fn open_pending_menu(&self) {
        // A menu is modal: nothing opens a second popup, and a request made by a
        // click waits until the button that asked for it is released.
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
        // The popup is opened here rather than tracked: `TrackPopupMenuEx` used to
        // block this whole frame loop for the menu's lifetime, and its system
        // window cannot be rounded or shadowed.
        let tree = project(&items);
        if let Some(session) = menu_window::Session::open(self, at, tree) {
            // The IME is no longer blocked by the modal loop, so the composition
            // that was being typed is dropped, as a lost focus drops it.
            if let Some(event) = self.discard_ime(self.hwnd.get()) {
                self.text(event);
            }
            self.menu_session.replace(Some(session));
            self.menu_tracking.set(true);
        }
    }

    /// Opens the dropdown of bar item `index`, replacing whatever menu was open.
    /// `armed` marks a dropdown whose opening click is still held down, which is
    /// the one its popup captures the mouse for.
    pub(super) fn open_bar_menu(&self, index: usize, armed: bool) {
        self.close_menu();
        let Some((tree, anchor, title)) = self.bar_branch(index) else {
            return;
        };
        if let Some(session) = menu_window::Session::open_bar(self, anchor, title, armed, tree) {
            // The IME is no longer blocked by a modal loop, so the composition
            // that was being typed is dropped, as a lost focus drops it.
            if let Some(event) = self.discard_ime(self.hwnd.get()) {
                self.text(event);
            }
            self.menu_session.replace(Some(session));
            self.menu_tracking.set(true);
            self.bar_last.set(index);
            self.bar_hot.set(Some(index));
        }
        self.redraw_bar();
    }

    /// Samples bar item `index` and its caption, and brings the HMENU projection
    /// the harness reads back in step with the model. This is where a dropdown's
    /// rows are sampled now: the system's tracking loop, and with it
    /// `WM_INITMENUPOPUP`, is gone.
    fn bar_branch(&self, index: usize) -> Option<(menu_window::Tree, menu_view::Rect, String)> {
        let hwnd = self.hwnd.get();
        if hwnd.is_null() {
            return None;
        }
        let anchor = bar_item_rect(hwnd, index)?;
        let slot = self.app.try_borrow().ok()?;
        let app = slot.as_deref()?;
        let mut slot = self.menu.try_borrow_mut().ok()?;
        let menu = slot.as_mut()?;
        menu.refresh(index, app);
        let title = menu.bar.get(index)?.title.clone();
        let items = model(app, menu.branch(index)?);
        (!items.is_empty()).then(|| (project(&items), anchor, title))
    }

    /// A click landed on the bar band. The item under the pointer opens its
    /// dropdown, or closes it when it is the one already open — the same toggle a
    /// click on a title gives in a native menu bar.
    pub(super) fn bar_clicked(&self) {
        let Some(index) = self.bar_item_under_cursor() else {
            return;
        };
        if self.bar_hot.get() == Some(index) && self.menu_open() {
            self.close_menu();
            return;
        }
        self.open_bar_menu(index, true);
    }

    /// The pointer moved onto the bar band. The item under it lights when the bar
    /// is active, and an open dropdown follows the pointer to its neighbour,
    /// which is what the system's own tracking used to do.
    pub(super) fn bar_moved(&self) {
        // The system only sends WM_NCMOUSELEAVE to a window that asked for it,
        // and the highlight must not outlive the pointer.
        let hwnd = self.hwnd.get();
        if !hwnd.is_null() {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: The struct describes this live window; the call only
            // registers interest in its non-client mouse leave.
            unsafe {
                TrackMouseEvent(&mut track);
            }
        }
        let Some(index) = self.bar_item_under_cursor() else {
            // Between two captions, where a native bar lights nothing.
            return;
        };
        if self.bar_menu_open() {
            if self.bar_hot.get() != Some(index) {
                self.open_bar_menu(index, false);
            }
        } else if self.bar_hot.get().is_some() && self.bar_hot.get() != Some(index) {
            self.bar_last.set(index);
            self.bar_hot.set(Some(index));
            self.redraw_bar();
        }
    }

    /// The pointer left the bar band. The highlight goes with it, unless the
    /// pointer is on its way into a dropdown, which stays open.
    pub(super) fn bar_left(&self) {
        if self.bar_menu_open() {
            return;
        }
        self.leave_bar();
    }

    /// The item under the cursor, in screen pixels. The bar's hit test is done
    /// against the item rectangles rather than the message's own point, so the
    /// same code answers a click and a move.
    fn bar_item_under_cursor(&self) -> Option<usize> {
        let mut point = POINT::default();
        // SAFETY: A read-only query of the desktop's cursor position.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return None;
        }
        self.bar_item_at(point)
    }

    /// Whether the bar claims `vk` before the app sees it: the keys that used to
    /// hand the whole bar to Win32's menu loop (Alt alone, F10, Alt plus a bar
    /// access key), and, once the bar is lit, every key until it decides to give
    /// one back.
    pub(super) fn bar_claims(&self, vk: u16, flags: Modifiers) -> bool {
        if flags.command() || flags.control() || flags.shift() {
            return false;
        }
        // Fullscreen takes the bar off the window, so its activation keys go
        // back to the app exactly as they did before the bar took over.
        if self.fullscreen.get().is_some() {
            return false;
        }
        if vk == VK_MENU || vk == VK_F10 {
            return true;
        }
        if flags.option() && self.menu_access_key(vk) {
            return true;
        }
        self.bar_hot.get().is_some()
    }

    /// Applies one key to the bar while no dropdown is open. Returns whether the
    /// bar kept the key: an unclaimed one ends bar mode and goes on to the app,
    /// which is what pressing an unclaimed letter does in a native bar.
    pub(super) fn bar_key(&self, vk: u16, down: bool) -> bool {
        // A release never changes the bar, and it is still the bar's once the
        // press was: the app must not see half of a chord.
        if !down {
            return true;
        }
        match vk {
            VK_MENU | VK_F10 => self.toggle_bar(),
            VK_ESCAPE => self.leave_bar(),
            VK_LEFT => self.step_bar(-1),
            VK_RIGHT => self.step_bar(1),
            VK_DOWN | VK_RETURN => {
                if let Some(index) = self.bar_hot.get() {
                    self.open_bar_menu(index, false);
                }
            }
            // There is nothing above the bar.
            VK_UP => {}
            _ => {
                if let Some(index) = self.bar_index_for_key(vk) {
                    self.open_bar_menu(index, false);
                    return true;
                }
                self.leave_bar();
                return false;
            }
        }
        true
    }

    /// `WM_SYSCOMMAND`'s `SC_KEYMENU`: Alt alone, or Alt plus a mnemonic, arrived
    /// as a command because the key itself was passed on by something that did
    /// not go through `offer_key`.
    pub(super) fn bar_key_menu(&self, key: u16) {
        let Some(letter) = char::from_u32(u32::from(key)) else {
            // A zero here is the bare Alt, whose key is what enters bar mode.
            self.toggle_bar();
            return;
        };
        if let Some(index) = self.bar_index_for_char(letter) {
            self.open_bar_menu(index, false);
        }
    }

    /// Enters bar mode (Alt or F10), or leaves it when it is already on.
    fn toggle_bar(&self) {
        if self.bar_hot.get().is_some() {
            self.leave_bar();
            return;
        }
        let count = self.bar_count();
        if count == 0 || self.fullscreen.get().is_some() {
            return;
        }
        let index = self.bar_last.get().min(count - 1);
        self.bar_hot.set(Some(index));
        self.redraw_bar();
    }

    /// Moves the lit item along the bar by `delta`, stopping at either end.
    fn step_bar(&self, delta: i32) {
        let count = self.bar_count() as i32;
        if count == 0 {
            return;
        }
        let current = self.bar_hot.get().unwrap_or(self.bar_last.get()) as i32;
        let next = (current + delta).clamp(0, count - 1) as usize;
        if self.bar_hot.get() == Some(next) {
            return;
        }
        self.bar_last.set(next);
        self.bar_hot.set(Some(next));
        self.redraw_bar();
    }

    /// Moves the open dropdown to the neighbouring bar item, which is what Right
    /// and Left mean at the ends of a bar menu.
    pub(super) fn walk_bar(&self, delta: i32) {
        let count = self.bar_count() as i32;
        if count == 0 {
            return;
        }
        let current = self.bar_hot.get().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, count - 1);
        if next != current {
            self.open_bar_menu(next as usize, false);
        }
    }

    /// Ends bar mode and repaints the band without a lit item.
    fn leave_bar(&self) {
        if self.bar_hot.replace(None).is_none() {
            return;
        }
        self.redraw_bar();
    }

    /// Repaints the bar band, which is where the one lit item is drawn. The paint
    /// itself arrives as `WM_NCPAINT`, after the system has painted the frame.
    fn redraw_bar(&self) {
        let hwnd = self.hwnd.get();
        if hwnd.is_null() || self.closing.get() || self.fullscreen.get().is_some() {
            return;
        }
        // SAFETY: A frame invalidation for this thread's live window; it only
        // schedules the paint, so it may run while a popup's session is borrowed.
        unsafe {
            RedrawWindow(hwnd, null(), null_mut(), RDW_INVALIDATE | RDW_FRAME);
        }
    }

    /// Paints the one lit bar item over the frame `DefWindowProc` just drew. With
    /// the system's menu loop gone there is no `ODS_HOTLIGHT` to ask for it, so
    /// the highlight is drawn here from the same `Kind::Bar` code every bar item
    /// has always been drawn with.
    pub(super) fn paint_hot_bar_item(&self, hwnd: HWND) {
        let Some(index) = self.bar_hot.get() else {
            return;
        };
        let Ok(menu) = self.menu.try_borrow() else {
            return;
        };
        let Some(menu) = menu.as_ref() else {
            return;
        };
        let Some(look) = menu
            .bar
            .get(index)
            .and_then(|item| menu.looks.table.get(&item.look))
        else {
            return;
        };
        let Some(rect) = bar_item_rect(hwnd, index) else {
            return;
        };
        // SAFETY: The window and its menu are live. The window DC is released
        // before returning, and the item rectangle is inside the window.
        unsafe {
            let mut frame: RECT = zeroed();
            if GetWindowRect(hwnd, &mut frame) == 0 {
                return;
            }
            let item_rect = RECT {
                left: rect.left - frame.left,
                top: rect.top - frame.top,
                right: rect.right - frame.left,
                bottom: rect.bottom - frame.top,
            };
            let hdc = GetWindowDC(hwnd);
            if hdc.is_null() {
                return;
            }
            // The bar dims its captions when the window is not the foreground one,
            // exactly as the system used to tell the owner-drawn item.
            let active = GetForegroundWindow() == hwnd;
            let item = DRAWITEMSTRUCT {
                CtlType: ODT_MENU,
                CtlID: 0,
                itemID: index as u32,
                itemAction: ODA_DRAWENTIRE,
                itemState: ODS_SELECTED | if active { 0 } else { ODS_INACTIVE },
                hwndItem: hwnd,
                hDC: hdc,
                rcItem: item_rect,
                itemData: menu.bar[index].look,
            };
            paint(&item, look, &menu.skin);
            ReleaseDC(hwnd, hdc);
        }
    }

    /// Closes whatever popups are open and hands the window back to the editor.
    /// `menu_tracking` keeps meaning "a menu is open": the app runs behind the
    /// menu now, and the prompt, menu-bar refresh and wake paths read the flag.
    pub(super) fn close_menu(&self) {
        // Taking the session first, then dropping it, destroys the popups' windows
        // while the editor still owns them; children go with their parents.
        let session = self.menu_session.take();
        self.menu_tracking.set(false);
        drop(session);
        if self.bar_hot.replace(None).is_some() {
            self.redraw_bar();
        }
    }
}

/// The rectangle of bar item `index` in screen pixels, or `None` when the bar
/// does not have that item. The bar is part of the window's non-client band, so
/// the system measures its items without the menu being tracked.
fn bar_item_rect(hwnd: HWND, index: usize) -> Option<menu_view::Rect> {
    // SAFETY: Both calls only query this window's live menu.
    unsafe {
        let bar = GetMenu(hwnd);
        if bar.is_null() {
            return None;
        }
        let mut rect: RECT = zeroed();
        if GetMenuItemRect(hwnd, bar, u32::try_from(index).ok()?, &mut rect) == 0 {
            return None;
        }
        Some(menu_view::Rect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
    }
}

impl Host {
    /// Menus take the title bar's colors: the theme's title-bar background, or
    /// the system's light or dark menu color without one. Highlights take the
    /// window's theme accent before any system accent.
    pub(super) fn menu_skin(&self) -> Skin {
        let (appearance, background, accent) = self.title_theme.get();
        let dark = appearance.unwrap_or(self.appearance.get()) == Appearance::Dark;
        Skin::new(dark, background, accent, self.dpi.get())
    }

    fn with_look<R>(&self, key: usize, f: impl FnOnce(&Look, &Skin) -> R) -> Option<R> {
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
    // SAFETY: The DC and rectangle come from WM_DRAWITEM for this item.
    unsafe { paint_at(item.hDC, item.rcItem, item.itemState, look, skin) };
    if matches!(look.kind, Kind::Item { .. }) {
        // Keep the system's own submenu arrow from drawing over the item. Only
        // the HMENU path has one; a self-drawn popup has no system decoration.
        // SAFETY: The item's DC is live for the call.
        unsafe {
            ExcludeClipRect(
                item.hDC,
                item.rcItem.left,
                item.rcItem.top,
                item.rcItem.right,
                item.rcItem.bottom,
            );
        }
    }
}

/// The body of [`paint`]: draws one row into any DC. The HMENU path and the
/// self-drawn popup share it, so the palette, the geometry, the check mark, the
/// arrow and the separator can never drift apart between the two.
///
/// # Safety
/// `hdc` is a live DC that `rect` lies inside.
unsafe fn paint_at(hdc: HDC, rect: RECT, state: u32, look: &Look, skin: &Skin) {
    let dpi = skin.dpi;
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
            }
        }
    }
}

/// The frame a popup's rows are painted in: where the panel sits inside its
/// window, how its rows are measured, and which one is lit. The popup window
/// keeps one so a hover can repaint the two rows it touched and nothing else.
pub(super) struct Rows<'a> {
    pub(super) rows: &'a [Row],
    pub(super) metrics: menu_view::Metrics,
    pub(super) panel: menu_view::Panel,
    pub(super) origin: menu_view::Point,
    pub(super) hot: Option<usize>,
}

impl Rows<'_> {
    /// Paints every row the panel is showing.
    ///
    /// # Safety
    /// `hdc` is a live DC whose origin is the popup window's top-left corner.
    pub(super) unsafe fn paint(&self, hdc: HDC, skin: &Skin) {
        let end = self
            .panel
            .offset
            .saturating_add(self.panel.visible_rows)
            .min(self.rows.len());
        for index in self.panel.offset..end {
            // SAFETY: The caller guarantees the DC is live and covers the panel.
            unsafe { self.paint_row(hdc, skin, index) };
        }
    }

    /// Paints one row and returns the rectangle it covered, which is exactly what
    /// has to be uploaded again.
    ///
    /// # Safety
    /// `hdc` is a live DC whose origin is the popup window's top-left corner.
    pub(super) unsafe fn paint_row(
        &self,
        hdc: HDC,
        skin: &Skin,
        index: usize,
    ) -> Option<menu_view::Rect> {
        let area = menu_view::row_rect(self.rows, self.metrics, self.panel, self.origin, index)?;
        let row = self.rows.get(index)?;
        let kind = match row.kind {
            menu_view::Kind::Separator => Kind::Separator,
            menu_view::Kind::Item => Kind::Item { submenu: false },
            menu_view::Kind::Submenu => Kind::Item { submenu: true },
        };
        // The same three pieces `populate` hands the HMENU: the caption with its
        // access key marked, the chord beside it, and the shape to draw. The
        // model keeps them apart so a self-drawn popup can decide for itself.
        let look = Look::new(&label(&row.text, row.mnemonic), &row.shortcut, kind);
        let mut state = 0;
        if self.hot == Some(index) {
            state |= ODS_SELECTED;
        }
        if !row.enabled {
            state |= ODS_GRAYED;
        }
        if row.checked {
            state |= ODS_CHECKED;
        }
        let rect = RECT {
            left: area.left,
            top: area.top,
            right: area.right,
            bottom: area.bottom,
        };
        // SAFETY: The caller guarantees the DC is live and covers `area`.
        unsafe { paint_at(hdc, rect, state, &look, skin) };
        Some(area)
    }
}

/// Measures a popup's rows with the menu font: the widest row and the tallest
/// text, which is everything `menu_view::Metrics` needs to lay them out.
///
/// # Safety
/// `hdc` is a live DC that can measure text.
pub(super) unsafe fn measure_rows(hdc: HDC, skin: &Skin, rows: &[Row]) -> (i32, i32) {
    let mut width = 0;
    let mut text_height = 0;
    // SAFETY: The skin's font is selected for the measurements and the previous
    // font is restored before returning.
    unsafe {
        let previous = SelectObject(hdc, skin.font);
        for row in rows
            .iter()
            .filter(|row| row.kind != menu_view::Kind::Separator)
        {
            let text = extent(hdc, &wide(&label(&row.text, row.mnemonic)), 0);
            let shortcut = if row.shortcut.is_empty() {
                0
            } else {
                extent(hdc, &wide(&row.shortcut), DT_NOPREFIX).0
            };
            width = width.max(menu_skin::popup_item_size(text, shortcut, skin.dpi).0);
            text_height = text_height.max(text.1);
        }
        SelectObject(hdc, previous);
    }
    (width.max(1), text_height)
}

/// The rows a popup draws, the payload each row runs, and the rows of each row's
/// own submenu, aligned by index so the view can name a row and the session can
/// act on the same one. The whole tree is projected once, when the menu opens,
/// because a submenu opens without asking the app anything.
fn project(items: &[Item]) -> menu_window::Tree {
    menu_window::Tree {
        rows: items.iter().map(Item::row).collect(),
        actions: items.iter().map(|item| item.action.clone()).collect(),
        submenus: items
            .iter()
            .map(|item| (!item.children.is_empty()).then(|| Box::new(project(&item.children))))
            .collect(),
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
                    mnemonic: Some('K'),
                    command: Some("copy".into()),
                    args: r#"{"x":3}"#.into(),
                    shortcut: Some("super+shift+c".into()),
                    ..Default::default()
                },
                MenuEntry {
                    caption: "Recent".into(),
                    children: vec![MenuEntry {
                        caption: "a.txt".into(),
                        command: Some("open_file".into()),
                        ..Default::default()
                    }],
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
        assert_eq!(items.len(), 3);
        // The caption, its mnemonic and its shortcut are three pieces of data
        // from here on; no '&' marker is left inside the text.
        assert_eq!(items[0].text, "Copy & Keep");
        assert_eq!(items[0].mnemonic, Some('K'));
        assert_eq!(items[0].shortcut, "Ctrl+Shift+C");
        assert_eq!(items[0].kind, menu_view::Kind::Item);
        assert!(!items[0].enabled && items[0].checked);
        assert_eq!(
            items[0].action,
            Some(Action::Named(MenuCommand {
                name: "copy".into(),
                args: r#"{"x":3}"#.into()
            }))
        );
        // The HMENU still gets the label it always got: the marker and the tab
        // are put back together only for the native projection.
        assert_eq!(
            native_label(&items[0].text, items[0].mnemonic, &items[0].shortcut),
            "Copy && &Keep\tCtrl+Shift+C"
        );
        // A row with children is a submenu even though it carries no command.
        assert_eq!(items[1].kind, menu_view::Kind::Submenu);
        assert_eq!(items[1].shortcut, "");
        let projected = rows(&items);
        assert_eq!(
            projected[0],
            Row {
                text: "Copy & Keep".into(),
                shortcut: "Ctrl+Shift+C".into(),
                mnemonic: Some('K'),
                kind: menu_view::Kind::Item,
                enabled: false,
                checked: true,
                children: Vec::new(),
            }
        );
        assert_eq!(projected[1].children.len(), 1);
        assert_eq!(projected[1].children[0].text, "a.txt");
        assert_eq!(items[2].action, Some(Action::Zoom));
        assert_eq!(accelerator("control+super+pageup"), "Ctrl+PgUp");
        assert_eq!(label("Find", Some('I')), "F&ind");
        assert_eq!(label("查找", Some('I')), "查找 (&I)");
        assert_eq!(label("Copy & Keep", Some('K')), "Copy && &Keep");
    }

    #[test]
    fn the_projected_tree_keeps_the_payload_of_every_submenu_row() {
        let items = model(
            &TestApp,
            &[MenuEntry {
                caption: "Recent".into(),
                children: vec![
                    MenuEntry {
                        caption: "a.txt".into(),
                        command: Some("open_file".into()),
                        args: r#"{"path":"a"}"#.into(),
                        ..Default::default()
                    },
                    MenuEntry {
                        caption: "More".into(),
                        children: vec![MenuEntry {
                            caption: "b.txt".into(),
                            command: Some("open_file".into()),
                            args: r#"{"path":"b"}"#.into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
        );
        let tree = project(&items);
        // Only the row with children is a submenu, and only it has a subtree.
        assert_eq!(tree.rows.len(), 1);
        assert_eq!(tree.actions, vec![None]);
        assert_eq!(tree.submenus.len(), 1);
        let branch = tree.submenus[0].as_deref().expect("a submenu");
        // A submenu's own rows keep their payloads, which the popup runs when one
        // of them is clicked; the HMENU projection never sees them again.
        assert_eq!(
            branch.actions[0],
            Some(Action::Named(MenuCommand {
                name: "open_file".into(),
                args: r#"{"path":"a"}"#.into()
            }))
        );
        // Nesting is carried to any depth: the third level is a tree of its own.
        let deeper = branch.submenus[1].as_deref().expect("a nested submenu");
        assert_eq!(deeper.rows[0].text, "b.txt");
        assert_eq!(deeper.submenus, vec![None]);
        // A row without children has no subtree, so the popup knows not to open
        // one just because the row was lit.
        assert_eq!(branch.submenus[0], None);
    }
}
