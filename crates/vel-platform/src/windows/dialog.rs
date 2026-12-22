//! The self-drawn alert dialog: a layered, rounded, shadowed panel in the
//! window's own theme, with a heading, wrapped detail text and pill buttons.
//!
//! Alerts used to be native TaskDialogs (or classic dialog templates when
//! ComCtl32 v6 was unavailable), which follow only the system's light or dark
//! mode and never take the app's theme colors. The palette, the panel shape and
//! the accent washes are the ones `menu_skin` and the self-drawn menus already
//! use, so every prompt — the update dialog, errors and the save prompt — looks
//! like something the app drew itself.
use super::{
    Host,
    menu::Skin,
    menu_window::{self, Surface},
    wide,
};
use crate::{
    menu_skin::{self, DialogButtonRole, DialogButtonState, Inset, Rgb},
    menu_view::{Point, Rect},
};
use std::{
    cell::Cell,
    ffi::c_void,
    mem::{size_of, zeroed},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
        SIZE, WPARAM,
    },
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, BeginPaint, CreateFontIndirectW, CreatePen,
        CreateSolidBrush, DEFAULT_GUI_FONT, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
        DT_TOP, DT_VCENTER, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, FillRect,
        GetDC, GetStockObject, HDC, HFONT, IntersectClipRect, NULL_BRUSH, PAINTSTRUCT, PS_SOLID,
        ReleaseDC, RestoreDC, RoundRect, SaveDC, SelectObject, SetBkMode, SetTextColor,
        TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{GetDpiForSystem, SystemParametersInfoForDpi},
        Input::KeyboardAndMouse::{
            EnableWindow, GetKeyState, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus,
            TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN,
            VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
        },
        WindowsAndMessaging::*,
    },
};
use windows_sys::w;

/// The dialog's own window class, registered beside the editor's so an alert is
/// never mistaken for a system dialog.
pub(super) const CLASS: *const u16 = w!("VelocityDialogWindow");

/// The messages the desktop harness uses to read a self-drawn alert's buttons.
/// A self-drawn dialog has no child controls and publishes no UI Automation, so
/// there is nothing else for another process to read.
const INFO_MESSAGE: *const u16 = w!("VelocityDialogInfo");
const CLICK_MESSAGE: *const u16 = w!("VelocityDialogClick");

thread_local! {
    static INFO_ID: Cell<u32> = const { Cell::new(0) };
    static CLICK_ID: Cell<u32> = const { Cell::new(0) };
}

/// WM_MOUSELEAVE, which this windows-sys release does not export.
const WM_MOUSELEAVE: u32 = 0x02a3;

/// Button ids start here, matching the native dialog's `FIRST_BUTTON`.
const FIRST_BUTTON: usize = 100;

/// Registers the dialog's window class and its harness messages. Shares the
/// session's instance and is unregistered with the editor's when it ends.
pub(super) fn register(instance: HINSTANCE) -> bool {
    register_class(instance).is_some()
}

/// Registers the class, returning whether this call created it: `Some(false)`
/// means another window (a standalone alert, or the running session) already
/// registered it for this instance.
fn register_class(instance: HINSTANCE) -> Option<bool> {
    // SAFETY: The arrow is a shared system cursor and needs no cleanup.
    let cursor = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(dialog_proc),
        hInstance: instance,
        hCursor: cursor,
        // Painted by UpdateLayeredWindow alone; no background to erase.
        style: 0,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: Both messages are static names; the returned ids are session-global.
    INFO_ID.with(|id| id.set(unsafe { RegisterWindowMessageW(INFO_MESSAGE) }));
    // SAFETY: The second message is also a static name.
    CLICK_ID.with(|id| id.set(unsafe { RegisterWindowMessageW(CLICK_MESSAGE) }));
    // SAFETY: RegisterClassExW copies the class data; the name is static.
    if unsafe { RegisterClassExW(&class) } != 0 {
        return Some(true);
    }
    // SAFETY: Reads the error of the registration that just failed.
    unsafe { (GetLastError() == ERROR_CLASS_ALREADY_EXISTS).then_some(false) }
}

fn info_message() -> u32 {
    INFO_ID.with(Cell::get)
}

fn click_message() -> u32 {
    CLICK_ID.with(Cell::get)
}

/// The body and heading fonts of one dialog, created for its display scale.
/// Both fall back to the stock GUI font, which is never deleted.
struct Fonts {
    body: HFONT,
    heading: HFONT,
    owned: bool,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
        // SAFETY: NONCLIENTMETRICSW is plain data; zeroed is valid until filled.
        let mut metrics: NONCLIENTMETRICSW = unsafe { zeroed() };
        metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
        // SAFETY: The buffer is a NONCLIENTMETRICSW of the size passed in.
        let ok = unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
                0,
                dpi,
            ) != 0
        };
        let mut body = null_mut();
        let mut heading = null_mut();
        if ok {
            // SAFETY: lfMessageFont is a LOGFONTW; CreateFontIndirectW copies it.
            unsafe {
                body = CreateFontIndirectW(&metrics.lfMessageFont);
                let mut heading_log = metrics.lfMessageFont;
                heading_log.lfWeight = FW_SEMIBOLD as i32;
                heading_log.lfHeight = (f64::from(heading_log.lfHeight) * 1.32).round() as i32;
                heading = CreateFontIndirectW(&heading_log);
            }
        }
        if body.is_null() || heading.is_null() {
            // SAFETY: Deleting only the fonts this call created.
            unsafe {
                if !body.is_null() {
                    DeleteObject(body);
                }
                if !heading.is_null() {
                    DeleteObject(heading);
                }
            }
            // SAFETY: Stock objects are shared and never deleted.
            let stock = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
            return Self {
                body: stock,
                heading: stock,
                owned: false,
            };
        }
        Self {
            body,
            heading,
            owned: true,
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        // SAFETY: These fonts were created for this dialog and are no longer selected.
        unsafe {
            DeleteObject(self.body);
            DeleteObject(self.heading);
        }
    }
}

fn colorref([r, g, b]: Rgb) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// The wrapped height of `text` inside `width` pixels, using the same flags the
/// painting pass draws with so the measured box is the one that is filled.
///
/// # Safety
/// `dc` is a live DC that can measure text.
unsafe fn wrapped_height(dc: HDC, font: HFONT, text: &[u16], width: i32) -> i32 {
    if text.len() <= 1 {
        return 0;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width.max(1),
        bottom: 0,
    };
    // SAFETY: The font is selected for the measurement and restored afterwards.
    unsafe {
        let previous = SelectObject(dc, font);
        DrawTextW(
            dc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_TOP,
        );
        SelectObject(dc, previous);
    }
    rect.bottom - rect.top
}

/// The single-line size of `text` in `font`.
///
/// # Safety
/// `dc` is a live DC that can measure text.
unsafe fn single_line(dc: HDC, font: HFONT, text: &[u16]) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: The font is selected for the measurement and restored afterwards.
    unsafe {
        let previous = SelectObject(dc, font);
        DrawTextW(
            dc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, previous);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// Draws text into `rect` in `color` with `font`. `flags` decides single-line
/// centering or wrapped paragraphs.
///
/// # Safety
/// `dc` is a live DC and `rect` lies inside it.
unsafe fn draw_text(dc: HDC, font: HFONT, text: &[u16], mut rect: RECT, color: Rgb, flags: u32) {
    if text.len() <= 1 {
        return;
    }
    // SAFETY: Font, color and background mode are restored before returning.
    unsafe {
        let previous_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        let previous_color = SetTextColor(dc, colorref(color));
        DrawTextW(dc, text.as_ptr(), -1, &mut rect, flags);
        SetTextColor(dc, previous_color);
        SelectObject(dc, previous_font);
    }
}

/// One open alert: its window, bitmap, measured layout and interaction state.
struct Dialog {
    hwnd: HWND,
    skin: Skin,
    fonts: Fonts,
    style: menu_skin::PopupStyle,
    dpi: u32,
    surface: Surface,
    /// The window's screen rectangle, shadow ring included.
    window: Rect,
    /// Where the panel's top-left corner sits inside the window.
    origin: Point,
    mask: Vec<u8>,
    title: Vec<u16>,
    detail: Vec<u16>,
    labels: Vec<Vec<u16>>,
    layout: menu_skin::DialogLayout,
    destructive: Option<usize>,
    scroll: i32,
    hot: Option<usize>,
    pressed: Option<usize>,
    focus: usize,
    drag: Option<(POINT, i32, i32)>,
    /// `Some(index)` when a button ran, `Some(usize::MAX)` when dismissed.
    answer: Option<usize>,
}

impl Dialog {
    fn panel(&self) -> Rect {
        Rect {
            left: self.origin.x,
            top: self.origin.y,
            right: self.origin.x + self.layout.width,
            bottom: self.origin.y + self.layout.height,
        }
    }

    fn rect(&self, inset: &Inset) -> RECT {
        RECT {
            left: self.origin.x + inset.left,
            top: self.origin.y + inset.top,
            right: self.origin.x + inset.right,
            bottom: self.origin.y + inset.bottom,
        }
    }

    /// The button under a window-client point, with the shadow ring and the
    /// panel's padding excluded.
    fn button_at(&self, x: i32, y: i32) -> Option<usize> {
        self.layout.button_at(x - self.origin.x, y - self.origin.y)
    }

    /// Repaints the whole surface from scratch: shadow, panel, heading, detail
    /// and buttons, then uploads it to the layered window.
    fn paint(&mut self) {
        let width = self.surface.width;
        let height = self.surface.height;
        let panel = self.panel();
        let bits = self.surface.bits;
        // SAFETY: The slice covers exactly this dialog's bitmap, which nothing
        // else reads or writes while it is painted.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        pixels.fill(0);
        menu_window::paint_shadow(pixels, width, height, panel, self.style);
        self.mask = menu_window::paint_panel(pixels, width, panel, self.style);
        let radius = menu_skin::clamp_radius(panel.width(), panel.height(), self.style.radius);
        let inset = menu_skin::px(2, self.dpi).max(1);
        let dc = self.surface.dc;
        // SAFETY: The clip keeps GDI inside the panel's opaque body; the DC
        // carries this dialog's bitmap and only this thread paints it.
        unsafe {
            menu_window::clip_to_panel(dc, panel, radius, inset, || {
                self.skin
                    .fill_background(dc, &menu_window::window_rect(panel));
                self.paint_content(dc);
            });
        }
        // SAFETY: Same bitmap as above, after GDI has finished with it.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        menu_window::guard_alpha(pixels, width, panel, &self.mask, panel);
        self.upload();
    }

    /// Draws the text and buttons inside the panel, in window coordinates.
    ///
    /// # Safety
    /// `dc` is a live DC clipped to the panel.
    unsafe fn paint_content(&self, dc: HDC) {
        let palette = self.skin.palette();
        let dpi = self.dpi;
        // SAFETY: Every rectangle is derived from this dialog's own layout.
        unsafe {
            draw_text(
                dc,
                self.fonts.heading,
                &self.title,
                self.rect(&self.layout.title),
                palette.text,
                DT_WORDBREAK | DT_NOPREFIX | DT_TOP,
            );
            if !self.detail.is_empty() && self.layout.detail.height() > 0 {
                let viewport = self.rect(&self.layout.detail);
                let saved = SaveDC(dc);
                IntersectClipRect(
                    dc,
                    viewport.left,
                    viewport.top,
                    viewport.right,
                    viewport.bottom,
                );
                if self.scroll > 0 {
                    // The wrapped text is drawn at its own full height, shifted
                    // up by the scroll offset; the clip decides what is visible.
                    let mut full = viewport;
                    full.top -= self.scroll;
                    full.bottom = full.top + self.layout.detail_content;
                    draw_text(
                        dc,
                        self.fonts.body,
                        &self.detail,
                        full,
                        menu_skin::dialog_detail_color(palette),
                        DT_WORDBREAK | DT_NOPREFIX | DT_TOP,
                    );
                } else {
                    draw_text(
                        dc,
                        self.fonts.body,
                        &self.detail,
                        viewport,
                        menu_skin::dialog_detail_color(palette),
                        DT_WORDBREAK | DT_NOPREFIX | DT_TOP,
                    );
                }
                RestoreDC(dc, saved);
                if self.layout.scrollable() {
                    self.paint_scrollbar(dc, viewport);
                }
            }
            self.paint_buttons(dc, palette, dpi);
        }
    }

    /// A slim thumb along the detail box's right edge, shown only while the
    /// detail text is taller than the box that shows it.
    ///
    /// # Safety
    /// `dc` is a live DC.
    unsafe fn paint_scrollbar(&self, dc: HDC, viewport: RECT) {
        let range = self.layout.scroll_range();
        if range <= 0 {
            return;
        }
        let palette = self.skin.palette();
        let width = menu_skin::px(3, self.dpi).max(1);
        let height = viewport.bottom - viewport.top;
        let total = self.layout.detail_content.max(1);
        let thumb = ((height as f32 * height as f32) / total as f32)
            .round()
            .max(menu_skin::px(20, self.dpi) as f32) as i32;
        let thumb = thumb.clamp(menu_skin::px(16, self.dpi), height);
        let travel = (height - thumb).max(0);
        let top = viewport.top + travel * self.scroll / range;
        let rect = RECT {
            left: viewport.right + menu_skin::px(4, self.dpi),
            top,
            right: viewport.right + menu_skin::px(4, self.dpi) + width,
            bottom: top + thumb,
        };
        // SAFETY: A temporary brush, deleted after filling.
        unsafe {
            let brush = CreateSolidBrush(colorref(menu_skin::dialog_thumb_color(palette)));
            if !brush.is_null() {
                FillRect(dc, &rect, brush);
                DeleteObject(brush);
            }
        }
    }

    /// Paints every button: its wash, its caption and, on the focused button,
    /// the accent focus ring.
    ///
    /// # Safety
    /// `dc` is a live DC clipped to the panel.
    unsafe fn paint_buttons(&self, dc: HDC, palette: menu_skin::MenuPalette, dpi: u32) {
        let radius = menu_skin::highlight_radius(dpi);
        for (index, label) in self.labels.iter().enumerate() {
            let Some(button) = self.layout.buttons.get(index) else {
                continue;
            };
            let role = if self.destructive == Some(index) {
                DialogButtonRole::Destructive
            } else if index == 0 {
                DialogButtonRole::Default
            } else {
                DialogButtonRole::Normal
            };
            let state = if self.pressed == Some(index) && self.hot == Some(index) {
                DialogButtonState::Pressed
            } else if self.hot == Some(index) {
                DialogButtonState::Hover
            } else {
                DialogButtonState::Rest
            };
            let (fill, text) = menu_skin::dialog_button_colors(palette, role, state);
            let rect = self.rect(button);
            // SAFETY: The button rectangle lies inside the clipped panel.
            unsafe {
                self.skin.fill_pill(dc, &rect, radius, fill);
                draw_text(
                    dc,
                    self.fonts.body,
                    label,
                    rect,
                    text,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                if self.focus == index {
                    let inset = menu_skin::px(1, dpi).max(1);
                    let ring = RECT {
                        left: rect.left + inset,
                        top: rect.top + inset,
                        right: rect.right - inset,
                        bottom: rect.bottom - inset,
                    };
                    let r = (radius - inset).max(0);
                    let pen = CreatePen(
                        PS_SOLID,
                        menu_skin::px(1, dpi).max(1),
                        colorref(menu_skin::dialog_focus_color(palette)),
                    );
                    if !pen.is_null() {
                        let old_pen = SelectObject(dc, pen);
                        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
                        RoundRect(
                            dc,
                            ring.left,
                            ring.top,
                            ring.right,
                            ring.bottom,
                            2 * r,
                            2 * r,
                        );
                        SelectObject(dc, old_brush);
                        SelectObject(dc, old_pen);
                        DeleteObject(pen);
                    }
                }
            }
        }
    }

    /// Hands the whole bitmap to the layered window.
    fn upload(&self) {
        let size = SIZE {
            cx: self.surface.width,
            cy: self.surface.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let at = POINT {
            x: self.window.left,
            y: self.window.top,
        };
        // SAFETY: The window and memory DC belong to this dialog, and the
        // bitmap it holds is the size passed in.
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &at,
                &size,
                self.surface.dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            );
        }
    }

    /// Finishes the modal loop with `result`; the first answer wins.
    fn finish(&mut self, result: usize) {
        if self.answer.is_none() {
            self.answer = Some(result);
            // Wake the blocking GetMessageW so the loop sees the answer.
            // SAFETY: The window is this dialog's own live window.
            unsafe {
                PostMessageW(self.hwnd, WM_NULL, 0, 0);
            }
        }
    }

    fn set_hot(&mut self, hot: Option<usize>) {
        if self.hot != hot {
            self.hot = hot;
            self.paint();
        }
    }

    fn move_focus(&mut self, delta: i32) {
        let count = self.labels.len() as i32;
        if count == 0 {
            return;
        }
        self.focus = (self.focus as i32 + delta).rem_euclid(count) as usize;
        self.paint();
    }

    fn scroll_by(&mut self, delta: i32) {
        let range = self.layout.scroll_range();
        if range <= 0 {
            return;
        }
        let next = (self.scroll - delta).clamp(0, range);
        if next != self.scroll {
            self.scroll = next;
            self.paint();
        }
    }

    /// Handles a message addressed to the dialog window. `None` lets
    /// `DefWindowProcW` see it.
    fn message(
        &mut self,
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        if message == info_message() && message != 0 {
            return Some(self.info(wparam) as LRESULT);
        }
        if message == click_message() && message != 0 {
            if let Some(index) = button_index(wparam, self.labels.len()) {
                self.finish(index);
            }
            return Some(0);
        }
        match message {
            WM_ERASEBKGND => Some(1),
            WM_PAINT => {
                // The panel is uploaded through UpdateLayeredWindow; a paint
                // only validates the window's region.
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: Standard begin/end pair for this window's paint region.
                unsafe {
                    BeginPaint(hwnd, &mut paint);
                    EndPaint(hwnd, &paint);
                }
                Some(0)
            }
            WM_MOUSEACTIVATE => Some(MA_ACTIVATE as LRESULT),
            WM_NCHITTEST => {
                let (x, y) = super::model::signed_pair(lparam);
                let local = (x - self.window.left, y - self.window.top);
                let panel = self.panel();
                let inside = local.0 >= panel.left
                    && local.0 < panel.right
                    && local.1 >= panel.top
                    && local.1 < panel.bottom;
                Some(if inside {
                    HTCLIENT as LRESULT
                } else {
                    HTTRANSPARENT as LRESULT
                })
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: The struct describes this live window.
                unsafe {
                    TrackMouseEvent(&mut track);
                }
                let (x, y) = super::model::signed_pair(lparam);
                if let Some((start, origin_x, origin_y)) = self.drag {
                    let mut cursor = POINT::default();
                    // SAFETY: A read-only query of the desktop cursor position.
                    if unsafe { GetCursorPos(&mut cursor) } != 0 {
                        let left = origin_x + (cursor.x - start.x);
                        let top = origin_y + (cursor.y - start.y);
                        // SAFETY: Moves this live layered window without changing
                        // its size or z-order.
                        unsafe {
                            SetWindowPos(
                                hwnd,
                                null_mut(),
                                left,
                                top,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                        self.window.left = left;
                        self.window.top = top;
                    }
                    return Some(0);
                }
                let hot = self.button_at(x, y);
                if self.pressed.is_some() && hot != self.hot {
                    // A press dragged off its button looks unpressed until the
                    // pointer is back over it.
                    self.hot = hot;
                    self.paint();
                } else {
                    self.set_hot(hot);
                }
                Some(0)
            }
            WM_MOUSELEAVE => {
                if self.drag.is_none() {
                    self.set_hot(None);
                }
                Some(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = super::model::signed_pair(lparam);
                if let Some(index) = self.button_at(x, y) {
                    // A press on a button is a click, never a drag, even if a
                    // previous press was left without its release.
                    self.drag = None;
                    self.pressed = Some(index);
                    self.focus = index;
                    self.hot = Some(index);
                    // SAFETY: Capture follows the pointer until the release.
                    unsafe {
                        SetCapture(hwnd);
                    }
                    self.paint();
                } else {
                    // Mouse coordinates are client-relative, and the frameless
                    // popup's client area is its window: the panel's bounds
                    // apply without a screen offset.
                    let panel = self.panel();
                    if panel.contains(Point { x, y }) {
                        let mut cursor = POINT::default();
                        // SAFETY: Read-only cursor query.
                        if unsafe { GetCursorPos(&mut cursor) } != 0 {
                            self.pressed = None;
                            self.drag = Some((cursor, self.window.left, self.window.top));
                            // SAFETY: Capture follows the drag until release.
                            unsafe {
                                SetCapture(hwnd);
                            }
                        }
                    }
                }
                Some(0)
            }
            WM_LBUTTONUP => {
                if let Some(index) = self.pressed.take() {
                    // Take the press before releasing capture: releasing sends
                    // WM_CAPTURECHANGED, which would otherwise clear it first.
                    // SAFETY: This dialog set the capture on press.
                    unsafe {
                        ReleaseCapture();
                    }
                    let (x, y) = super::model::signed_pair(lparam);
                    if self.button_at(x, y) == Some(index) {
                        self.finish(index);
                    } else {
                        self.paint();
                    }
                } else if self.drag.take().is_some() {
                    // SAFETY: This dialog set the capture on press.
                    unsafe {
                        ReleaseCapture();
                    }
                }
                Some(0)
            }
            WM_CANCELMODE => {
                // A modal loop or a system gesture took over: drop the press
                // and the drag so the next release cannot complete them.
                self.drag = None;
                if self.pressed.take().is_some() {
                    self.paint();
                }
                Some(0)
            }
            WM_CAPTURECHANGED => {
                self.drag = None;
                if self.pressed.take().is_some() {
                    self.paint();
                }
                Some(0)
            }
            WM_MOUSEWHEEL => {
                let delta = (wparam >> 16) as u16 as i16 as i32;
                let step = menu_skin::px(48, self.dpi);
                self.scroll_by(delta * step / 120);
                Some(0)
            }
            WM_KEYDOWN => {
                match wparam as u16 {
                    VK_TAB => {
                        // SAFETY: A read-only key-state query for this thread.
                        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
                        self.move_focus(if shift { -1 } else { 1 });
                    }
                    VK_RIGHT | VK_DOWN => self.move_focus(1),
                    VK_LEFT | VK_UP => self.move_focus(-1),
                    VK_RETURN | VK_SPACE => {
                        if !self.labels.is_empty() {
                            let index = self.focus.min(self.labels.len() - 1);
                            self.finish(index);
                        }
                    }
                    VK_ESCAPE => self.finish(usize::MAX),
                    _ => return None,
                }
                Some(0)
            }
            WM_CLOSE => {
                // Closing the alert, like Escape, never confirms an action.
                self.finish(usize::MAX);
                Some(0)
            }
            WM_COMMAND => {
                let id = wparam & 0xffff;
                if let Some(index) = button_index(id, self.labels.len()) {
                    self.finish(index);
                }
                Some(0)
            }
            WM_ACTIVATE => {
                if (wparam & 0xffff) as u32 == WA_INACTIVE {
                    self.drag = None;
                    self.hot = None;
                    self.pressed = None;
                    self.paint();
                }
                Some(0)
            }
            _ => None,
        }
    }

    /// Answers the desktop harness's question about this dialog's buttons: `0`
    /// is the count, `1 + index` the button's top-left and `0x100 + 1 + index`
    /// its size, both relative to the window and packed into 16 bits per axis.
    fn info(&self, wparam: WPARAM) -> usize {
        if wparam == 0 {
            return self.labels.len();
        }
        let pack = |a: i32, b: i32| -> usize {
            let low = (a as u32) & 0xffff;
            let high = (b as u32) & 0xffff;
            (low | (high << 16)) as usize
        };
        let index = wparam & !0xff;
        let value = wparam & 0xff;
        let Some(button) = self.layout.buttons.get(value.saturating_sub(1)) else {
            return 0;
        };
        if index == 0x100 {
            pack(button.right - button.left, button.bottom - button.top)
        } else {
            pack(self.origin.x + button.left, self.origin.y + button.top)
        }
    }
}

/// The zero-based button behind a control id, or a harness message's wparam.
fn button_index(id: usize, buttons: usize) -> Option<usize> {
    id.checked_sub(FIRST_BUTTON)
        .filter(|index| *index < buttons)
}

/// The dialog's window procedure. The state lives in `GWLP_USERDATA` for the
/// life of the window, like the editor's host pointer.
unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Win32 supplies CREATESTRUCTW during WM_NCCREATE. lpCreateParams
    // is the boxed Dialog that `alert` keeps alive through the modal loop.
    let pointer = unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            let pointer = create.lpCreateParams.cast::<Dialog>();
            if !pointer.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, pointer as isize);
            }
            pointer
        } else {
            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Dialog
        }
    };
    if message == WM_NCDESTROY {
        // SAFETY: Clear the slot before the window ceases to exist.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
    }
    // SAFETY: The pointer, if present, is the live Dialog described above.
    if let Some(dialog) = unsafe { pointer.as_mut() } {
        match catch_unwind(AssertUnwindSafe(|| {
            dialog.message(hwnd, message, wparam, lparam)
        })) {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(_) => {
                // A panic must not leave the modal loop waiting forever.
                dialog.finish(usize::MAX);
                return 0;
            }
        }
    }
    // SAFETY: Forward only messages we did not consume.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Shows a modal, themed alert owned by `owner` and returns the zero-based
/// button that ran, or `usize::MAX` when it was dismissed. Returns `None` when
/// the dialog cannot be created, so the caller can fall back to a native one.
pub(super) fn alert(
    host: &Host,
    owner: HWND,
    title: &str,
    detail: &str,
    buttons: &[&str],
    destructive: Option<usize>,
) -> Option<usize> {
    alert_with(host.menu_skin(), owner, title, detail, buttons, destructive)
}

/// Shows a themed alert for a failure before any editor window exists, in the
/// system's light or dark palette. The dialog class is registered for the
/// duration of the call when `run` never got far enough to register it.
pub(super) fn standalone_alert(title: &str, detail: &str, buttons: &[&str]) -> bool {
    // SAFETY: Reads this process's module handle; no allocation is retained.
    let instance = unsafe { GetModuleHandleW(null()) };
    if instance.is_null() {
        return false;
    }
    let Some(registered) = register_class(instance) else {
        return false;
    };
    // SAFETY: The dialog class was just registered or already existed.
    let skin = unsafe {
        let dark = super::window::system_appearance() == crate::Appearance::Dark;
        Skin::new(dark, None, None, GetDpiForSystem())
    };
    let shown = alert_with(skin, null_mut(), title, detail, buttons, None).is_some();
    if registered {
        // SAFETY: This call registered the class and the dialog window is gone.
        unsafe {
            UnregisterClassW(CLASS, instance);
        }
    }
    shown
}

/// The body of both alert entry points: builds the panel from `skin`, runs the
/// modal loop around it and returns the button that ran.
fn alert_with(
    skin: Skin,
    owner: HWND,
    title: &str,
    detail: &str,
    buttons: &[&str],
    destructive: Option<usize>,
) -> Option<usize> {
    let dpi = skin.dpi();
    let palette = skin.palette();
    let style = menu_skin::PopupStyle::new(palette, dpi);
    let fonts = Fonts::new(dpi);
    let title_wide = wide(title);
    let detail_wide = if detail.is_empty() {
        vec![0]
    } else {
        wide(detail)
    };
    let labels: Vec<Vec<u16>> = buttons.iter().map(|button| wide(button)).collect();
    // SAFETY: A screen DC, released before returning; nothing is drawn on it.
    let dc = unsafe { GetDC(null_mut()) };
    if dc.is_null() {
        return None;
    }
    let button_sizes: Vec<(i32, i32)> = labels
        .iter()
        .map(|label| {
            // SAFETY: The screen DC measures the dialog's own font.
            let size = unsafe { single_line(dc, fonts.body, label) };
            menu_skin::dialog_button_size(size, dpi)
        })
        .collect();
    // SAFETY: The screen DC measures the dialog's own heading font.
    let title_width = unsafe { single_line(dc, fonts.heading, &title_wide).0 };
    let buttons_width = {
        let gap = menu_skin::px(8, dpi);
        let total: i32 = button_sizes.iter().map(|(width, _)| *width).sum();
        total + gap * (button_sizes.len() as i32 - 1).max(0)
    };
    let margin = menu_skin::px(16, dpi);
    let outset = style.outset();
    let mut frame: RECT = RECT::default();
    // SAFETY: Read-only geometry query for the live owner window.
    unsafe {
        if GetWindowRect(owner, &mut frame) == 0 || (frame.left == 0 && frame.right == 0) {
            frame = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
        }
    }
    let work = menu_window::work_area(
        owner,
        POINT {
            x: (frame.left + frame.right) / 2,
            y: (frame.top + frame.bottom) / 2,
        },
    );
    let available_width = (work.width() - 2 * outset - 2 * margin).max(1);
    let available_height = (work.height() - 2 * outset - 2 * margin).max(1);
    let content = (title_width.max(buttons_width)).max(menu_skin::px(260, dpi));
    let width = menu_skin::dialog_width(dpi, content, available_width);
    let inner = (width - 2 * menu_skin::dialog_padding(dpi)).max(1);
    // SAFETY: The screen DC measures wrapped heights with the dialog's fonts.
    let title_height = unsafe { wrapped_height(dc, fonts.heading, &title_wide, inner) };
    // SAFETY: The screen DC measures wrapped text with the dialog's body font.
    let detail_height = unsafe { wrapped_height(dc, fonts.body, &detail_wide, inner) };
    // SAFETY: The DC is no longer needed.
    unsafe {
        ReleaseDC(null_mut(), dc);
    }
    let layout = menu_skin::dialog_layout(
        dpi,
        width,
        title_height,
        detail_height,
        &button_sizes,
        available_height,
    );
    let margin = margin + outset;
    let left = ((frame.left + frame.right) / 2 - layout.width / 2).clamp(
        work.left + margin,
        (work.right - margin - layout.width).max(work.left + margin),
    );
    let top = ((frame.top + frame.bottom) / 2 - layout.height / 2).clamp(
        work.top + margin,
        (work.bottom - margin - layout.height).max(work.top + margin),
    );
    let window = Rect {
        left: left - outset,
        top: top - outset,
        right: left - outset + layout.width + 2 * outset,
        bottom: top - outset + layout.height + 2 * outset,
    };
    let surface = Surface::new(window.width(), window.height())?;
    let mut dialog = Box::new(Dialog {
        hwnd: null_mut(),
        skin,
        fonts,
        style,
        dpi,
        surface,
        window,
        origin: Point {
            x: outset,
            y: outset,
        },
        mask: Vec::new(),
        title: title_wide,
        detail: detail_wide,
        labels,
        layout,
        destructive,
        scroll: 0,
        hot: None,
        pressed: None,
        focus: 0,
        drag: None,
        answer: None,
    });
    let pointer = &mut *dialog as *mut Dialog;
    // SAFETY: The class is registered in `run`, the owner is the live editor
    // window, and `dialog` outlives the window because the modal loop below
    // runs inside this call.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            CLASS,
            null(),
            WS_POPUP,
            window.left,
            window.top,
            window.width(),
            window.height(),
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            pointer.cast::<c_void>(),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    dialog.hwnd = hwnd;
    // The dialog has no caption, so its title is never drawn: it names the
    // window for the desktop harness, the same way Alert dialogs did.
    let caption = wide("Velocity");
    // SAFETY: The window is live and the title buffer dies with this call.
    unsafe {
        SetWindowTextW(hwnd, caption.as_ptr());
    }
    dialog.paint();
    // SAFETY: The owner is the live editor window; disabling it while the alert
    // is up is what makes the alert modal.
    let owner_enabled = unsafe { IsWindowEnabled(owner) != 0 };
    // SAFETY: The window was just created on this thread; the owner is the live
    // editor window, disabled while the alert is up so the alert is modal.
    unsafe {
        if owner_enabled {
            EnableWindow(owner, 0);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    let answer = loop {
        if let Some(answer) = dialog.answer {
            break answer;
        }
        let mut message = MSG::default();
        // SAFETY: The modal loop runs on the GUI thread, which owns the dialog.
        let got = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if got == -1 {
            break usize::MAX;
        }
        if got == 0 {
            // WM_QUIT arrived while the alert was up: hand it back to the
            // editor's loop and treat the alert as dismissed.
            // SAFETY: Reposts the quit message that GetMessageW just took.
            unsafe {
                PostQuitMessage(message.wParam as i32);
            }
            break usize::MAX;
        }
        // SAFETY: Standard message translation and dispatch for this thread.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    };
    // SAFETY: Tear down our window before the surface and skin are dropped,
    // and re-enable the owner only if this dialog disabled it.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        if owner_enabled && IsWindow(owner) != 0 {
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
            SetFocus(owner);
        }
    }
    if crate::memory_pressure::enabled() {
        let bytes = dialog.surface.bytes();
        if bytes > 0 {
            crate::memory_guard::windows::request_close_release(bytes);
        }
    }
    Some(answer)
}
