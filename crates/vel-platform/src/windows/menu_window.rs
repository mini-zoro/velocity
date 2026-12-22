//! The self-drawn popups: one layered window per open menu, carrying a rounded,
//! shadowed panel and the rows `menu.rs` already knows how to paint.
//!
//! A native popup cannot be styled, cannot spill past the editor's client area
//! (so the GPU renderer cannot draw it) and blocks the frame loop for its whole
//! lifetime. Everything here is Win32 around the pure geometry in `menu_view`;
//! the row painter itself stays in `menu.rs`, so the menu bar and a popup keep
//! one implementation of the palette, the check mark, the arrow and the rule.
//!
//! A session is the whole chain: the popup a click opened, the submenu a row of
//! it opened, and so on down. Every window in the chain is owned by the editor
//! rather than by its parent, so destroying the editor destroys the chain, and
//! closing a parent popup takes its children with it because they are dropped
//! together. The windows overlap, so everything that looks at the pointer works
//! in screen coordinates and asks the deepest panel that contains it.
use super::{
    Event, Host,
    menu::{self, Action, Skin},
    wide,
};
use crate::{
    menu_skin,
    menu_view::{self, Hit, Level, Nav, Point, Rect, Row, State},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BeginPaint,
        ClientToScreen, CreateCompatibleDC, CreateDIBSection, CreateRoundRectRgn, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, EndPaint, GetDC, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
        MonitorFromPoint, PAINTSTRUCT, ReleaseDC, SelectClipRgn, SelectObject,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
        },
        WindowsAndMessaging::*,
    },
};
use windows_sys::w;

/// The popup's own window class, registered beside the editor's so a popup is
/// never mistaken for a system menu (or for an editor window).
pub(super) const CLASS: *const u16 = w!("VelocityMenuWindow");

/// The message through which the desktop harness asks a popup, or the editor,
/// which row is lit. A self-drawn menu publishes no UI Automation and keeps no
/// `MF_HILITE`, so there is nothing else for another process to read; the answer
/// is the lit row's model index plus one, and zero when nothing is lit.
const STATE_MESSAGE: *const u16 = w!("VelocityMenuState");

thread_local! {
    /// The value `RegisterWindowMessageW` gave `STATE_MESSAGE`, or zero until the
    /// class is registered. Only the GUI thread registers it and only this thread
    /// answers it.
    static STATE_ID: Cell<u32> = const { Cell::new(0) };
}

/// The registered id of [`STATE_MESSAGE`], which every process that registers
/// the same name sees.
pub(super) fn state_message() -> u32 {
    STATE_ID.with(Cell::get)
}

/// The hover timer that opens a submenu. It is set on the editor window rather
/// than on a popup because popups never take the focus, so the editor's message
/// loop is the one that sees WM_TIMER. The id only has to be unique per window,
/// and the editor's only other timer is the sizing one.
pub(super) const HOVER_TIMER: usize = 2;

/// How long a submenu waits before opening when the system does not say, which
/// is the Windows default for the same setting.
const DEFAULT_SHOW_DELAY: u32 = 400;

/// WM_MOUSELEAVE, which this windows-sys release does not export even though the
/// rest of the mouse messages are there.
const WM_MOUSELEAVE: u32 = 0x02a3;

/// Registers the popup's window class. It shares the session's instance and is
/// unregistered with the editor's when the session ends.
pub(super) fn register(instance: HINSTANCE) -> bool {
    // SAFETY: The arrow is a shared system cursor and needs no cleanup.
    let cursor = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(menu_proc),
        hInstance: instance,
        hCursor: cursor,
        // A layered window is painted by UpdateLayeredWindow alone: it has no
        // background to erase, and WM_ERASEBKGND says so as well.
        style: 0,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: RegisterWindowMessageW registers a name for the session; the name
    // is a static literal.
    STATE_ID.with(|id| id.set(unsafe { RegisterWindowMessageW(STATE_MESSAGE) }));
    // SAFETY: RegisterClassExW copies the class data, and the class name is a
    // static literal that outlives the registration.
    unsafe { RegisterClassExW(&class) != 0 }
}

/// One popup's rows, the command behind each row, and the rows each row's own
/// submenu shows. It is the model projected into a tree once, when the menu
/// opens, so any depth of submenu can be shown without asking the app again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tree {
    pub(super) rows: Vec<Row>,
    pub(super) actions: Vec<Option<Action>>,
    /// `submenus[i]` holds the rows of row `i`'s submenu, if it has one.
    pub(super) submenus: Vec<Option<Box<Tree>>>,
}

/// Everything a popup is built from, resolved before its window exists: the
/// rows, how they were measured, and the panel's place on screen. Splitting it
/// out keeps the two ways a popup is born — under a click or a bar item, and
/// against a parent row — down to where they differ, which is the placement alone.
struct Layout {
    tree: Tree,
    level: Level,
    metrics: menu_view::Metrics,
    panel: menu_view::Panel,
    /// The panel's rectangle in screen pixels.
    placed: Rect,
    style: menu_skin::PopupStyle,
    /// The panel's name, which only the desktop harness reads: a popup has no
    /// caption, so its title is free to say which bar item or row it belongs to,
    /// and the title is the one piece of window state another process can read.
    title: String,
}

/// The open chain of popups, root first. The last popup is the one the keyboard
/// drives and the one a click is applied to.
pub(super) struct Session {
    /// The editor window: every popup in the chain is owned by it, and it is
    /// where the hover timer is set.
    owner: HWND,
    /// The host the popups report to. The session lives inside that very host,
    /// so this cannot dangle, and a popup window's user data needs it before
    /// the window proc can run.
    host: *const Host,
    dpi: u32,
    skin: Rc<Skin>,
    popups: Vec<Popup>,
    /// The submenu row a hover timer is waiting on, as `(popup, row)`.
    pending: Option<(usize, usize)>,
    /// Whether the session took the mouse capture because it opened while a
    /// button was still down, which is what makes a press-drag-release menu work.
    armed: bool,
}

/// What one key asked of the whole session.
enum Outcome {
    /// Nothing that outlives the popup that handled the key.
    None,
    /// Close every popup in the chain.
    CloseAll,
    /// Run this command once the chain is gone.
    Run(Action),
    /// Move the open dropdown this many items along the menu bar.
    Walk(i32),
}

impl Session {
    /// Models, lays out, paints and shows the first popup of a chain, anchored
    /// at the click point `at`. Nothing here blocks: the caller keeps its frame
    /// loop.
    pub(super) fn open(host: &Host, at: POINT, tree: Tree) -> Option<Self> {
        let anchor = Rect {
            left: at.x,
            top: at.y,
            right: at.x,
            bottom: at.y,
        };
        Self::spawn(
            host,
            anchor,
            Level::Context,
            // A context menu only opens once the button that asked for it is
            // released, so it never takes the capture.
            host.pressed.get() != 0,
            tree,
            String::from("Menu"),
        )
    }

    /// Opens the first popup of a chain under a menu bar item: the same window a
    /// context menu opens, anchored to the item's rectangle instead of a click.
    /// `armed` marks a dropdown whose opening click is still held down.
    pub(super) fn open_bar(
        host: &Host,
        anchor: Rect,
        title: String,
        armed: bool,
        tree: Tree,
    ) -> Option<Self> {
        Self::spawn(host, anchor, Level::Bar, armed, tree, title)
    }

    fn spawn(
        host: &Host,
        anchor: Rect,
        level: Level,
        armed: bool,
        tree: Tree,
        title: String,
    ) -> Option<Self> {
        let owner = host.hwnd.get();
        if owner.is_null() || tree.rows.is_empty() {
            return None;
        }
        let dpi = host.dpi.get();
        let skin = Rc::new(host.menu_skin());
        let mut session = Self {
            owner,
            host: host as *const Host,
            dpi,
            skin,
            popups: Vec::new(),
            pending: None,
            armed: false,
        };
        let layout = root_layout(owner, &session.skin, dpi, tree, anchor, level, title);
        let popup = Popup::new(&session, layout)?;
        session.popups.push(popup);
        if armed {
            // The click that asked for this menu is still down, so the chain
            // follows the pointer itself until it is released. Everything the
            // pointer does then arrives at this one window, which is why every
            // hit test in the chain is done in screen coordinates.
            session.armed = true;
            // SAFETY: The popup was created on this thread and is live; the
            // session releases the capture before it drops the window.
            unsafe { SetCapture(session.popups[0].hwnd) };
        }
        Some(session)
    }

    /// Where the chain starts: a bar dropdown navigates the bar, while a menu
    /// opened at a point has nothing on either side of it.
    fn level(&self) -> Level {
        self.popups
            .first()
            .map_or(Level::Context, |popup| popup.level)
    }

    /// The lit row of the popup `hwnd`, by its model index.
    fn hot_row(&self, hwnd: HWND) -> Option<usize> {
        self.popups
            .iter()
            .find(|popup| popup.hwnd == hwnd)
            .and_then(|popup| popup.hot)
    }

    /// Gives up the capture the opening press took while keeping the menu open,
    /// which is what releasing that press on the bar itself means.
    fn disarm(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        // SAFETY: Both calls only give up the capture this session took; another
        // window's capture is left alone.
        unsafe {
            if self
                .popups
                .first()
                .is_some_and(|popup| GetCapture() == popup.hwnd)
            {
                ReleaseCapture();
            }
        }
    }

    /// Handles the pointer at `at` (screen pixels): lights the row under it and
    /// arms the hover timer of a submenu row. Windows of the chain overlap, so
    /// this works on the deepest panel that contains the point.
    fn pointer(&mut self, at: Point) {
        let Some(depth) = self.under(at) else {
            // Outside every panel. A menu stays open until something dismisses
            // it, but its submenus and its highlight do not survive the pointer
            // leaving them.
            self.dehover();
            return;
        };
        // Anything deeper than the popup under the pointer hangs off a row the
        // pointer has left. Moving into a submenu arrives here with that submenu
        // as the deepest popup, so it is not closed by its own hover; moving back
        // onto the row that opened it keeps it too, which is what stops a
        // submenu from closing and reopening while the pointer crosses the few
        // pixels the two panels share.
        let row = self.popups[depth].hit_at(at);
        let keeps = self.keeps_child(depth, row);
        if !keeps {
            self.close_deeper(depth);
        }
        self.popups[depth].set_hot(row);
        match row {
            Some(index) if !keeps && self.popups[depth].opens_submenu(index) => {
                self.arm_hover(depth, index);
            }
            Some(_) if keeps => {}
            _ => self.cancel_hover(),
        }
    }

    /// Whether the popup at `depth` already has a submenu open for `row`, which
    /// is the one case where hovering the row does not close or reopen anything.
    /// Only its own child counts: a grandchild hangs off a row the pointer is
    /// further away from.
    fn keeps_child(&self, depth: usize, row: Option<usize>) -> bool {
        let Some(row) = row else {
            return false;
        };
        self.popups.len() == depth + 2 && self.popups[depth + 1].from == Some((depth, row))
    }

    /// The command the row under `at` runs, which is what a click on it means.
    fn action_at(&self, at: Point) -> Option<Action> {
        let depth = self.under(at)?;
        let row = self.popups[depth].hit_at(at)?;
        self.popups[depth].action(row)
    }

    /// Applies one key to the deepest popup, which is the one the keyboard is
    /// pointing at.
    fn key(&mut self, key: menu_view::Key) -> Outcome {
        let Some(depth) = self.popups.len().checked_sub(1) else {
            return Outcome::None;
        };
        let nav = {
            let popup = &self.popups[depth];
            menu_view::navigate(key, &popup.tree.rows, popup.state())
        };
        match nav {
            Nav::Move(hot) => {
                self.popups[depth].focus(hot);
                Outcome::None
            }
            Nav::Open(index) => {
                self.open_submenu(depth, index);
                // A submenu the keyboard opens starts on its first row, so Enter
                // runs it and the arrows walk on from there rather than from
                // nothing.
                if let Some(child) = self.popups.get_mut(depth + 1) {
                    let first = menu_view::first_selectable(&child.tree.rows);
                    child.focus(first);
                }
                Outcome::None
            }
            Nav::Activate(index) => match self.popups[depth].action(index) {
                Some(action) => Outcome::Run(action),
                None => Outcome::None,
            },
            // Escape on a submenu drops one level; on the popup a click opened,
            // or on the bar's own dropdown, it ends the session.
            Nav::Close => {
                if self.close_deepest() {
                    Outcome::None
                } else {
                    Outcome::CloseAll
                }
            }
            Nav::CloseAll => Outcome::CloseAll,
            Nav::Turn(pages) => {
                self.popups[depth].turn(pages);
                Outcome::None
            }
            // A popup's own submenu is never open while it is the deepest one,
            // so there is nothing here to close by name yet.
            Nav::CloseSubmenu | Nav::Idle => Outcome::None,
            // Right and Left at the ends of a bar dropdown walk the bar, which
            // owns the neighbouring menus rather than this popup.
            Nav::Walk(delta) => Outcome::Walk(delta),
        }
    }

    /// Scrolls the popup under `at` by one page per wheel turn.
    fn wheel(&mut self, at: Point, delta: i32) {
        let Some(depth) = self.under(at) else {
            return;
        };
        // A wheel message is a page in the direction it turned, whatever the
        // notch size the device reports.
        if delta != 0 {
            self.popups[depth].turn(delta.signum());
        }
    }

    /// The timer that opens a submenu has fired.
    fn hover_timeout(&mut self) {
        // SAFETY: Only this session's own timer is removed.
        unsafe { KillTimer(self.owner, HOVER_TIMER) };
        let Some((depth, row)) = self.pending.take() else {
            return;
        };
        // The pointer may have moved without a message arriving here, because a
        // window that holds the capture sends them somewhere else, so the row
        // under the cursor is what decides whether the submenu still opens.
        let mut cursor = POINT::default();
        // SAFETY: A read-only query of the desktop's cursor position.
        if unsafe { GetCursorPos(&mut cursor) } == 0 {
            return;
        }
        let at = Point {
            x: cursor.x,
            y: cursor.y,
        };
        if self.under(at) != Some(depth) || self.popups[depth].hit_at(at) != Some(row) {
            return;
        }
        self.open_submenu(depth, row);
    }

    /// The pointer left a popup. If it is on its way into another one of the
    /// chain, that popup's own move handles it; only leaving all of them closes
    /// the submenus and clears the highlight.
    fn left(&mut self, at: Point) {
        if self.under(at).is_some() {
            return;
        }
        self.dehover();
    }

    /// The popup whose panel holds `at`, deepest first: the panels of a chain
    /// overlap, and the deepest one is the one drawn on top.
    fn under(&self, at: Point) -> Option<usize> {
        self.popups
            .iter()
            .rposition(|popup| popup.panel_screen().contains(at))
    }

    /// Drops every popup deeper than `depth`, which is what closing a parent
    /// does to the submenus that hang off it.
    fn close_deeper(&mut self, depth: usize) {
        if self.popups.len() <= depth + 1 {
            return;
        }
        self.cancel_hover();
        self.popups.truncate(depth + 1);
    }

    /// Drops the deepest popup alone and says whether there was one to drop.
    fn close_deepest(&mut self) -> bool {
        if self.popups.len() <= 1 {
            return false;
        }
        self.cancel_hover();
        self.popups.truncate(self.popups.len() - 1);
        true
    }

    /// Closes every submenu and clears every highlight, keeping the popup the
    /// user is still looking at.
    fn dehover(&mut self) {
        self.cancel_hover();
        self.popups.truncate(1);
        for popup in &mut self.popups {
            popup.set_hot(None);
        }
    }

    /// Starts the hover timer for the submenu of row `row` in popup `depth`.
    fn arm_hover(&mut self, depth: usize, row: usize) {
        if self.pending == Some((depth, row)) {
            return;
        }
        self.pending = Some((depth, row));
        let delay = show_delay();
        // SAFETY: The editor window is live, and setting the timer again with
        // the same id restarts it, which is what moving along a run of submenu
        // rows wants.
        unsafe {
            SetTimer(self.owner, HOVER_TIMER, delay, None);
        }
    }

    fn cancel_hover(&mut self) {
        if self.pending.take().is_some() {
            // SAFETY: Only this session's own timer on the editor hwnd.
            unsafe {
                KillTimer(self.owner, HOVER_TIMER);
            }
        }
    }

    /// Shows the submenu of row `row` in popup `depth`, against that row and to
    /// the right of the panel, or to its left when the work area ends there.
    fn open_submenu(&mut self, depth: usize, row: usize) {
        self.cancel_hover();
        // The keyboard can ask for a second row's submenu while the first one is
        // still showing, and a popup has one submenu at a time.
        self.close_deeper(depth);
        let Some((tree, parent, row_rect)) = self.submenu_of(depth, row) else {
            return;
        };
        let title = self.popups[depth].tree.rows[row].text.clone();
        let layout = submenu_layout(
            self.owner, &self.skin, self.dpi, tree, parent, row_rect, title,
        );
        let Some(mut popup) = Popup::new(self, layout) else {
            return;
        };
        popup.from = Some((depth, row));
        self.popups.push(popup);
    }

    /// The rows, the parent panel and the row rectangle that describe the
    /// submenu of `row`, all in screen pixels.
    fn submenu_of(&self, depth: usize, row: usize) -> Option<(Tree, Rect, Rect)> {
        let popup = self.popups.get(depth)?;
        let tree = popup.tree.submenus.get(row)?.as_deref()?.clone();
        Some((tree, popup.panel_screen(), popup.row_screen(row)?))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel_hover();
        if self.armed {
            // SAFETY: Both calls only ask about, and give up, the capture this
            // session took; another window's capture is left alone.
            unsafe {
                if self
                    .popups
                    .first()
                    .is_some_and(|popup| GetCapture() == popup.hwnd)
                {
                    ReleaseCapture();
                }
            }
        }
        // The popups drop here, destroying their windows before their surfaces.
    }
}

/// One open popup: its window, its bitmap, and the rows it shows.
struct Popup {
    hwnd: HWND,
    skin: Rc<Skin>,
    tree: Tree,
    level: Level,
    metrics: menu_view::Metrics,
    panel: menu_view::Panel,
    /// Where the panel's top-left corner sits inside the window, which is the
    /// shadow's outset on every side.
    origin: Point,
    /// The window's own rectangle in screen pixels, which the first upload
    /// places the popup with.
    window: Rect,
    style: menu_skin::PopupStyle,
    surface: Surface,
    /// The alpha the panel wants at each pixel of its bounding rectangle. GDI
    /// paints rows with an alpha of zero, so this is what puts the panel back.
    mask: Vec<u8>,
    hot: Option<usize>,
    /// The `(popup, row)` this submenu was opened from, which is what a pointer
    /// returning to that row is matched against. `None` for the popup a click
    /// opened.
    from: Option<(usize, usize)>,
}

impl Popup {
    /// Builds the popup's window, paints its surface and shows it. The layout
    /// has already decided everything about where it goes.
    fn new(session: &Session, layout: Layout) -> Option<Self> {
        let origin = Point {
            x: layout.style.outset(),
            y: layout.style.outset(),
        };
        let window = menu_view::window_rect(layout.placed, origin.x);
        let surface = Surface::new(window.width(), window.height())?;
        let hwnd = create(session.owner, session.host, window)?;
        // The popup has no caption, so its title is never drawn: it names the
        // panel for the desktop harness, which has no other way to read which
        // menu a popup window belongs to.
        let title = wide(&layout.title);
        // SAFETY: The window was just created on this thread and the title is a
        // NUL-terminated buffer that dies with this call.
        unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
        let mut popup = Self {
            hwnd,
            skin: Rc::clone(&session.skin),
            tree: layout.tree,
            level: layout.level,
            metrics: layout.metrics,
            panel: layout.panel,
            origin,
            window,
            style: layout.style,
            surface,
            mask: Vec::new(),
            hot: None,
            from: None,
        };
        popup.paint_all();
        popup.upload(None);
        // SAFETY: The window was created on this thread, is still hidden, and is
        // WS_EX_NOACTIVATE, so showing it cannot steal the editor's focus.
        unsafe {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // A submenu that opens is above the popup that opened it, whatever
            // order the owner's band happened to keep after an earlier submenu
            // was closed.
            SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        Some(popup)
    }

    /// The popup's navigation state, as the pure view expects it.
    fn state(&self) -> State {
        State {
            hot: self.hot,
            open: false,
            level: self.level,
        }
    }

    /// The command the row at `index` runs, or `None` for a separator, a submenu
    /// or a disabled row.
    fn action(&self, index: usize) -> Option<Action> {
        let row = self.tree.rows.get(index)?;
        if !row.enabled || row.kind != menu_view::Kind::Item {
            return None;
        }
        self.tree.actions.get(index)?.clone()
    }

    /// Whether the row at `index` opens a submenu of its own.
    fn opens_submenu(&self, index: usize) -> bool {
        let Some(row) = self.tree.rows.get(index) else {
            return false;
        };
        row.enabled
            && row.kind == menu_view::Kind::Submenu
            && self.tree.submenus.get(index).is_some_and(Option::is_some)
    }

    /// The panel's box in screen pixels.
    fn panel_screen(&self) -> Rect {
        Rect {
            left: self.window.left + self.origin.x,
            top: self.window.top + self.origin.y,
            right: self.window.left + self.origin.x + self.panel.width,
            bottom: self.window.top + self.origin.y + self.panel.height,
        }
    }

    /// The row at `index` in screen pixels, which is what a submenu anchors to
    /// and what a hover repaints. `None` when the panel is not showing it.
    fn row_screen(&self, index: usize) -> Option<Rect> {
        let panel = self.panel_screen();
        menu_view::row_rect(
            &self.tree.rows,
            self.metrics,
            self.panel,
            Point::default(),
            index,
        )
        .map(|rect| Rect {
            left: rect.left + panel.left,
            top: rect.top + panel.top,
            right: rect.right + panel.left,
            bottom: rect.bottom + panel.top,
        })
    }

    /// The row under `at` (screen pixels), or `None` when the point is on the
    /// panel's own padding or outside it.
    fn hit_at(&self, at: Point) -> Option<usize> {
        let panel = self.panel_screen();
        let local = Point {
            x: at.x - panel.left,
            y: at.y - panel.top,
        };
        match menu_view::hit(
            &self.tree.rows,
            self.metrics,
            self.panel,
            Point::default(),
            local,
        ) {
            Hit::Row(index) => Some(index),
            _ => None,
        }
    }

    /// Lights `hot` and repaints only the rows whose appearance changed, which is
    /// what keeps a hover down to one small upload.
    fn set_hot(&mut self, hot: Option<usize>) {
        if self.hot == hot {
            return;
        }
        let previous = self.hot;
        self.hot = hot;
        if let Some(dirty) = self.repaint_rows(previous, hot) {
            self.upload(Some(dirty));
        }
    }

    /// Moves the highlight to `hot`, scrolling the panel when the row is outside
    /// the slice it is showing.
    fn focus(&mut self, hot: Option<usize>) {
        self.set_hot(hot);
        let Some(index) = hot else {
            return;
        };
        let offset = self.panel.offset;
        // Revealing moves the offset, and a page that starts on taller rows
        // fits fewer of them, which can push the row out again. Both only ever
        // move forwards, so this settles well inside one pass per row.
        for _ in 0..self.tree.rows.len().max(1) {
            let before = (self.panel.offset, self.panel.visible_rows);
            self.panel.reveal(index);
            self.panel.refit(&self.tree.rows, self.metrics);
            if (self.panel.offset, self.panel.visible_rows) == before {
                break;
            }
        }
        if self.panel.offset != offset {
            self.repaint_panel();
        }
    }

    /// Turns the visible slice by `pages`, stopping at either end of the list.
    fn turn(&mut self, pages: i32) {
        let page = self.panel.visible_rows.max(1) as i32;
        let offset = self.panel.offset;
        self.panel
            .scroll(pages.saturating_mul(page), self.tree.rows.len());
        self.panel.refit(&self.tree.rows, self.metrics);
        if self.panel.offset != offset {
            self.repaint_panel();
        }
    }

    /// The rows this popup paints, as the shared painter wants them.
    fn rows(&self) -> menu::Rows<'_> {
        menu::Rows {
            rows: &self.tree.rows,
            metrics: self.metrics,
            panel: self.panel,
            origin: self.origin,
            hot: self.hot,
        }
    }

    /// Redraws the two rows that changed and returns the rectangle covering them.
    fn repaint_rows(&mut self, previous: Option<usize>, hot: Option<usize>) -> Option<Rect> {
        let rects: Vec<Rect> = [previous, hot]
            .into_iter()
            .flatten()
            .filter_map(|index| {
                menu_view::row_rect(
                    &self.tree.rows,
                    self.metrics,
                    self.panel,
                    self.origin,
                    index,
                )
            })
            .collect();
        if rects.is_empty() {
            return None;
        }
        let rows = self.rows();
        // SAFETY: The clip keeps GDI inside the panel's opaque body, and the rows
        // are painted with the same painter the whole panel was.
        unsafe {
            let (radius, inset) = self.clip();
            clip_to_panel(self.surface.dc, self.panel_rect(), radius, inset, || {
                for rect in &rects {
                    self.skin
                        .fill_background(self.surface.dc, &window_rect(*rect));
                }
                rows.paint(self.surface.dc, &self.skin);
            });
        }
        let area = rects.iter().copied().reduce(|area, rect| Rect {
            left: area.left.min(rect.left),
            top: area.top.min(rect.top),
            right: area.right.max(rect.right),
            bottom: area.bottom.max(rect.bottom),
        })?;
        let bits = self.surface.bits;
        // SAFETY: The slice covers exactly this popup's bitmap, which nothing else
        // reads or writes while it is painted.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        guard_alpha(
            pixels,
            self.surface.width,
            self.panel_rect(),
            &self.mask,
            area,
        );
        Some(area)
    }

    /// Repaints every row the panel is showing after the visible slice moved,
    /// and uploads the panel so the rows that scrolled in appear.
    fn repaint_panel(&mut self) {
        let panel = self.panel_rect();
        let rows = self.rows();
        // SAFETY: The clip keeps GDI inside the panel's opaque body, and the DC
        // carries this popup's bitmap.
        unsafe {
            let (radius, inset) = self.clip();
            clip_to_panel(self.surface.dc, panel, radius, inset, || {
                self.skin
                    .fill_background(self.surface.dc, &window_rect(panel));
                rows.paint(self.surface.dc, &self.skin);
            });
        }
        let bits = self.surface.bits;
        // SAFETY: The slice covers exactly this popup's bitmap, which nothing
        // else reads or writes while it is painted.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        guard_alpha(pixels, self.surface.width, panel, &self.mask, panel);
        self.upload(Some(panel));
    }

    /// Paints the whole surface: shadow, panel, border and every visible row.
    fn paint_all(&mut self) {
        let width = self.surface.width;
        let height = self.surface.height;
        let panel = self.panel_rect();
        let bits = self.surface.bits;
        // SAFETY: The slice covers exactly this popup's bitmap, which nothing else
        // reads or writes while it is painted.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        pixels.fill(0);
        paint_shadow(pixels, width, height, panel, self.style);
        self.mask = paint_panel(pixels, width, panel, self.style);
        let rows = self.rows();
        // SAFETY: The window is not shown yet, and the DC carries the bitmap the
        // rows are being painted into.
        unsafe {
            let (radius, inset) = self.clip();
            clip_to_panel(self.surface.dc, panel, radius, inset, || {
                rows.paint(self.surface.dc, &self.skin);
            });
        }
        // SAFETY: Same bitmap as above, after GDI has finished with it.
        let pixels = unsafe { std::slice::from_raw_parts_mut(bits, self.surface.bytes()) };
        guard_alpha(pixels, width, panel, &self.mask, panel);
    }

    /// The panel's box inside the window.
    fn panel_rect(&self) -> Rect {
        Rect {
            left: self.origin.x,
            top: self.origin.y,
            right: self.origin.x + self.panel.width,
            bottom: self.origin.y + self.panel.height,
        }
    }

    /// The corner radius and the inset of the clip that keeps GDI inside the
    /// panel's opaque body.
    fn clip(&self) -> (i32, i32) {
        (
            menu_skin::clamp_radius(self.panel.width, self.panel.height, self.style.radius),
            menu_skin::px(2, self.skin.dpi()).max(1),
        )
    }

    /// Hands the bitmap to the window. `dirty` limits the upload to one rectangle
    /// of the surface, which is what keeps a hover from re-sending every pixel.
    fn upload(&self, dirty: Option<Rect>) -> bool {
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
        match dirty {
            None => {
                let at = POINT {
                    x: self.window.left,
                    y: self.window.top,
                };
                // SAFETY: The window and the memory DC belong to this popup, and
                // the bitmap it holds is the size passed in.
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
                    ) != 0
                }
            }
            Some(rect) => {
                let dirty = RECT {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                };
                let at = POINT {
                    x: self.window.left,
                    y: self.window.top,
                };
                let origin = POINT::default();
                // The position, the size and the source origin repeat what the
                // window already has: Windows only applies a dirty rectangle when
                // the rest of the update is spelled out, and it reports success
                // without it while changing nothing on screen.
                let info = UPDATELAYEREDWINDOWINFO {
                    cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                    hdcDst: null_mut(),
                    pptDst: &at,
                    psize: &size,
                    hdcSrc: self.surface.dc,
                    pptSrc: &origin,
                    crKey: 0,
                    pblend: &blend,
                    dwFlags: ULW_ALPHA,
                    prcDirty: &dirty,
                };
                // SAFETY: The window and DC are live; `info`, `at`, `origin` and
                // `dirty` outlive the call.
                unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info) != 0 }
            }
        }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        let surface_bytes = self.surface.bytes();
        // SAFETY: This GUI thread created the window. Clearing the slot first
        // stops a message still in flight from reaching a Host that is already
        // gone; the check keeps a window the system already destroyed alone.
        unsafe {
            if !self.hwnd.is_null() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                if IsWindow(self.hwnd) != 0 {
                    DestroyWindow(self.hwnd);
                }
            }
        }
        if crate::memory_pressure::enabled() && surface_bytes > 0 {
            crate::memory_guard::windows::request_close_release(surface_bytes);
        }
    }
}

impl Host {
    /// Whether a self-drawn menu is open, which is what the keyboard, the mouse
    /// and the frame loop all have to agree on.
    pub(super) fn menu_open(&self) -> bool {
        // Creating a popup window sends messages straight back into this thread's
        // window procedure, and the popup that started it is built while the
        // session is borrowed. A borrow in flight therefore means a session is
        // being worked on and the menu is open: answering `true` is what keeps
        // those re-entrant messages from reaching the editor, and borrowing here
        // would panic instead.
        self.menu_session
            .try_borrow()
            .map_or(true, |session| session.is_some())
    }

    /// Handles a message addressed to a popup window. `None` lets `DefWindowProc`
    /// see it, which is what every message not listed here wants.
    pub(super) fn menu_message(
        &self,
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            WM_ERASEBKGND => Some(1),
            WM_MOUSEACTIVATE => Some(MA_NOACTIVATE as LRESULT),
            WM_PAINT => {
                // The panel is uploaded through UpdateLayeredWindow, so a paint
                // only has to validate its region or the window will spin on it.
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: Standard begin/end pair for this window's paint region.
                unsafe {
                    BeginPaint(hwnd, &mut paint);
                    EndPaint(hwnd, &paint);
                }
                Some(0)
            }
            WM_MOUSEMOVE => {
                // The pointer crossing from a parent row into its submenu leaves
                // this window without any other message, so ask for one. The
                // request is spent by the leave it produces, which is why it is
                // made again on every move.
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: The struct describes this live window; the call only
                // registers interest in its mouse leave.
                unsafe {
                    TrackMouseEvent(&mut track);
                }
                self.menu_pointer(hwnd, message, lparam);
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.menu_left();
                Some(0)
            }
            WM_MOUSEWHEEL => {
                self.menu_wheeled(wparam, lparam);
                Some(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_RBUTTONDOWN
            | WM_RBUTTONDBLCLK | WM_RBUTTONUP => {
                self.menu_pointer(hwnd, message, lparam);
                Some(0)
            }
            _ if message == state_message() && message != 0 => {
                // What the desktop harness asks: which row this popup has lit.
                Some(self.menu_hot_row(hwnd) as LRESULT)
            }
            _ => None,
        }
    }

    /// Whether the open menu is a bar dropdown, which is the one Alt and F10
    /// close and the one Left and Right walk.
    pub(super) fn bar_menu_open(&self) -> bool {
        self.menu_session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.level() == Level::Bar)
    }

    /// The lit row of the popup `hwnd`, one past its model index so that zero
    /// means nothing is lit. Only the desktop harness reads this: a self-drawn
    /// popup has no `MF_HILITE` for another process to query.
    fn menu_hot_row(&self, hwnd: HWND) -> usize {
        self.menu_session
            .borrow()
            .as_ref()
            .and_then(|session| session.hot_row(hwnd))
            .map_or(0, |hot| hot + 1)
    }

    /// Mouse handling for a popup: the point is turned into screen pixels,
    /// because the window that receives it is not necessarily the one under the
    /// pointer. A move tracks the row, or follows a bar dropdown onto its
    /// neighbour; a release runs the row it is on and closes the chain, except
    /// over the bar, which only leaves the menu open; a press outside every panel
    /// dismisses it.
    fn menu_pointer(&self, hwnd: HWND, message: u32, lparam: LPARAM) {
        let (x, y) = super::model::signed_pair(lparam);
        let mut screen = POINT { x, y };
        // SAFETY: Mouse message coordinates are client-relative to this live
        // popup; the conversion writes into a local point.
        unsafe {
            ClientToScreen(hwnd, &mut screen);
        }
        let at = Point {
            x: screen.x,
            y: screen.y,
        };
        let mut invoked = None;
        let mut close = false;
        let mut switch = None;
        {
            let mut slot = self.menu_session.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return;
            };
            match message {
                WM_MOUSEMOVE => {
                    session.pointer(at);
                    // A bar dropdown follows the pointer onto a neighbouring bar
                    // item even while the press that opened it still holds the
                    // capture, which is what makes dragging along the bar work.
                    if session.level() == Level::Bar
                        && let Some(index) = self.bar_item_at(screen)
                        && self.bar_hot.get() != Some(index)
                    {
                        switch = Some((index, session.armed));
                    }
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                    // A press outside the chain dismisses it, and the click that
                    // dismissed it is not passed on (a native menu's first
                    // outside click only closes).
                    if session.under(at).is_some() {
                        session.pointer(at);
                    } else {
                        close = true;
                    }
                }
                WM_LBUTTONUP => {
                    // Releasing the press that opened a bar dropdown on the bar
                    // itself keeps the menu open, without the capture: that is
                    // the moment a native menu turns from dragging into sticky.
                    // Everywhere else the row under the point runs on release,
                    // so dragging off it cancels the click.
                    if session.armed
                        && session.level() == Level::Bar
                        && self.bar_item_at(screen).is_some()
                    {
                        session.disarm();
                    } else {
                        invoked = session.action_at(at);
                        close = true;
                    }
                }
                // Any other release dismisses the menu, as it always has.
                _ => close = true,
            }
        }
        if let Some((index, armed)) = switch {
            self.open_bar_menu(index, armed);
        } else if close {
            self.close_menu();
        }
        if let Some(action) = invoked {
            self.enqueue(Event::Named(action));
        }
    }

    /// The pointer left a popup: if it left every popup of the chain, the
    /// highlight clears and the submenus close, while the menu itself stays open.
    fn menu_left(&self) {
        let mut cursor = POINT::default();
        // SAFETY: A read-only query of the desktop's cursor position.
        if unsafe { GetCursorPos(&mut cursor) } == 0 {
            return;
        }
        let at = Point {
            x: cursor.x,
            y: cursor.y,
        };
        let mut slot = self.menu_session.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return;
        };
        session.left(at);
    }

    /// A wheel turn over the chain scrolls the popup under the pointer. The
    /// wheel's position arrives in screen pixels, unlike a mouse message's.
    pub(super) fn menu_wheeled(&self, wparam: WPARAM, lparam: LPARAM) {
        let (x, y) = super::model::signed_pair(lparam);
        let delta = (wparam >> 16) as u16 as i16 as i32;
        let mut slot = self.menu_session.borrow_mut();
        if let Some(session) = slot.as_mut() {
            session.wheel(Point { x, y }, delta);
        }
    }

    /// The hover timer fired: open the submenu the pointer has been resting on.
    pub(super) fn menu_hover_timeout(&self) {
        let mut slot = self.menu_session.borrow_mut();
        if let Some(session) = slot.as_mut() {
            session.hover_timeout();
        }
    }

    /// Applies one menu key. Returns whether the key belonged to the menu, which
    /// is always true while one is open: a menu is modal, and the only keys that
    /// reach the system are the ones `system_menu_chord` claims first.
    pub(super) fn menu_navigate(&self, key: menu_view::Key, down: bool) -> bool {
        if !down {
            // Only the press does anything; a held arrow repeats its press.
            return true;
        }
        let outcome = {
            let mut slot = self.menu_session.borrow_mut();
            match slot.as_mut() {
                Some(session) => session.key(key),
                None => return false,
            }
        };
        match outcome {
            Outcome::None => {}
            Outcome::CloseAll => self.close_menu(),
            // The chain goes first so the command runs against a closed menu; the
            // event carries the payload, so nothing here still needs the popup.
            Outcome::Run(action) => {
                self.close_menu();
                self.enqueue(Event::Named(action));
            }
            Outcome::Walk(delta) => self.walk_bar(delta),
        }
        true
    }
}

/// The popup's window procedure. It reaches the host through `GWLP_USERDATA`,
/// exactly as the editor class does, and the host owns the popup state.
unsafe extern "system" fn menu_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Win32 supplies CREATESTRUCTW during WM_NCCREATE. lpCreateParams
    // comes from `create`, which passes the live Host the session belongs to.
    let pointer = unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            let pointer = create.lpCreateParams.cast::<Host>();
            if !pointer.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, pointer as isize);
            }
            pointer
        } else {
            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host
        }
    };
    if message == WM_NCDESTROY {
        // SAFETY: Clear the slot before the window ceases to exist.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
    }
    // SAFETY: The pointer, if present, comes from the live Host described above.
    if let Some(host) = unsafe { pointer.as_ref() } {
        match catch_unwind(AssertUnwindSafe(|| {
            host.menu_message(hwnd, message, wparam, lparam)
        })) {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(_) => {
                if let Some(runtime) = host.runtime.upgrade() {
                    runtime
                        .failure
                        .replace(Some(format!("panic processing Win32 message {message:#x}")));
                    runtime.stop.set(true);
                }
                return 0;
            }
        }
    }
    // SAFETY: Forward only messages we did not consume, with the original arguments.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Lays a menu out for an anchor: how wide its rows are, how many of them fit
/// between the anchor and the work area's edge, and where the panel goes. A
/// click is a zero-sized anchor, so a context menu and a bar dropdown share this.
fn root_layout(
    owner: HWND,
    skin: &Skin,
    dpi: u32,
    tree: Tree,
    anchor: Rect,
    level: Level,
    title: String,
) -> Layout {
    let style = menu_skin::PopupStyle::new(skin.palette(), dpi);
    let metrics = metrics_for(skin, &tree.rows, dpi);
    let origin = style.outset();
    let work = work_area(
        owner,
        POINT {
            x: anchor.left,
            y: anchor.top,
        },
    );
    let panel = menu_view::layout(&tree.rows, metrics, room(work, anchor, origin));
    let placed = menu_view::place(panel.size(), anchor, work, origin);
    Layout {
        tree,
        level,
        metrics,
        panel,
        placed,
        style,
        title,
    }
}

/// Lays a submenu out against the row that opened it: against the parent's right
/// edge, flipped to its left when the work area ends before it, and no taller
/// than the room on the roomier side of the row.
fn submenu_layout(
    owner: HWND,
    skin: &Skin,
    dpi: u32,
    tree: Tree,
    parent: Rect,
    row: Rect,
    title: String,
) -> Layout {
    let style = menu_skin::PopupStyle::new(skin.palette(), dpi);
    let metrics = metrics_for(skin, &tree.rows, dpi);
    let origin = style.outset();
    let work = work_area(
        owner,
        POINT {
            x: row.left,
            y: row.top,
        },
    );
    let panel = menu_view::layout(&tree.rows, metrics, room(work, row, origin));
    let placed = menu_view::cascade(parent, row, panel.size(), work, origin, dpi);
    Layout {
        tree,
        level: Level::Submenu,
        metrics,
        panel,
        placed,
        style,
        title,
    }
}

/// How much height a panel may take when it opens against `anchor`: the roomier
/// side of it, less the ring the shadow needs, and at least one row's worth so a
/// menu in a tiny work area still opens.
fn room(work: Rect, anchor: Rect, outset: i32) -> i32 {
    let before = anchor.top - work.top;
    let after = work.bottom - anchor.bottom;
    (before.max(after) - outset).max(1)
}

/// The rows as the view measures them: the widest row and the tallest text,
/// which is everything `menu_view::Metrics` needs to lay them out.
fn metrics_for(skin: &Skin, rows: &[Row], dpi: u32) -> menu_view::Metrics {
    let (width, text_height) = measure(skin, rows);
    menu_view::Metrics::new(text_height, width, dpi)
}

/// How long the shell waits before opening the menu under the pointer, which is
/// the same delay the native menus use.
fn show_delay() -> u32 {
    let mut delay = 0u32;
    // SAFETY: SPI_GETMENUSHOWDELAY writes one DWORD into the buffer it is given.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETMENUSHOWDELAY, 0, (&mut delay as *mut u32).cast(), 0) != 0
    };
    if ok && delay > 0 {
        delay
    } else {
        DEFAULT_SHOW_DELAY
    }
}

/// Creates the hidden popup window, owned by the editor so that destroying the
/// editor destroys every popup with it.
fn create(owner: HWND, host: *const Host, window: Rect) -> Option<HWND> {
    // SAFETY: The class is registered in `run`, the owner is the live editor
    // window, and `host` outlives the window because the session that builds the
    // popup lives inside it.
    let hwnd = unsafe {
        CreateWindowExW(
            // No WS_EX_TRANSPARENT (that is the drag image's flag, and it would let
            // every click through) and no WS_EX_TOPMOST (a native menu sits above
            // its owner, not above every other application). Owning every popup
            // from the editor rather than from its parent is what keeps a hidden
            // parent from hiding its submenu, and keeps creation order as the
            // chain's z-order.
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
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
            host.cast::<c_void>(),
        )
    };
    (!hwnd.is_null()).then_some(hwnd)
}

/// Measures the rows with the menu font. A screen DC is enough here and costs no
/// GDI object of its own.
fn measure(skin: &Skin, rows: &[Row]) -> (i32, i32) {
    // SAFETY: A screen DC, released before returning; the skin's font is restored
    // by `measure_rows`.
    unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return (1, 0);
        }
        let size = menu::measure_rows(dc, skin, rows);
        ReleaseDC(null_mut(), dc);
        size
    }
}

/// The work area of the monitor the anchor landed on, which is what a popup and
/// its shadow have to stay inside.
pub(super) fn work_area(owner: HWND, at: POINT) -> Rect {
    // SAFETY: Both calls only query the desktop; the monitor handle is checked
    // before use and the owner's rectangle is a valid fallback.
    let work = unsafe {
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        super::window::monitor_info(monitor).map(|info| info.monitorInfo.rcWork)
    };
    let work = work.unwrap_or_else(|| {
        let mut frame: RECT = RECT::default();
        // SAFETY: A read-only geometry query for this host's live window.
        unsafe { GetWindowRect(owner, &mut frame) };
        frame
    });
    Rect {
        left: work.left,
        top: work.top,
        right: work.right,
        bottom: work.bottom,
    }
}

/// One premultiplied, top-down 32-bit DIB and the memory DC that carries it. This
/// follows `drag_image`'s proven upload path, but the surface belongs to the
/// popup rather than to a thread-local singleton, because a menu has to keep its
/// pixels between hover repaints.
pub(super) struct Surface {
    pub(super) dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) bits: *mut u8,
}

impl Surface {
    pub(super) fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // A negative height makes the rows top-down, so nothing is flipped.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        // SAFETY: The header describes the buffer the call allocates; the bitmap
        // owns it until this surface is dropped.
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        // SAFETY: Same header, same allocation; `bits` is written only on success.
        let bitmap =
            unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if dc.is_null() || bitmap.is_null() || bits.is_null() {
            // SAFETY: Both handles were created for this surface and are unused.
            unsafe {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                if !dc.is_null() {
                    DeleteDC(dc);
                }
            }
            return None;
        }
        // SAFETY: Both objects are live and compatible.
        let previous = unsafe { SelectObject(dc, bitmap) };
        Some(Self {
            dc,
            bitmap,
            previous,
            width,
            height,
            bits: bits.cast(),
        })
    }

    /// How many bytes the bitmap holds: four per pixel, with no row padding.
    pub(super) fn bytes(&self) -> usize {
        (self.width * self.height * 4) as usize
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Every object here was created for this surface; the bitmap is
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

thread_local! {
    /// Shadow corners are identical for every popup of the same shape and color,
    /// so they outlive the window that first needed them. Only the GUI thread
    /// paints, so a thread-local cache needs no lock.
    static SHADOW_TILES: RefCell<HashMap<(i32, i32, menu_skin::Rgb, u8), ShadowTile>> =
        RefCell::new(HashMap::new());
}

/// One premultiplied corner of a shadow, and the straight-edge profile that the
/// same falloff gives, so a panel of any size costs a lookup per pixel instead of
/// a blur.
#[derive(Clone)]
struct ShadowTile {
    /// Side of the square corner: the panel's radius plus the blur's falloff.
    side: i32,
    corner: Vec<[u8; 4]>,
    /// `profile[d + blur]` is one pixel `d` pixels outside the shadow's edge.
    profile: Vec<[u8; 4]>,
    /// A pixel well inside the shape, where the shadow is at full strength.
    body: [u8; 4],
}

impl ShadowTile {
    fn new(radius: i32, blur: i32, color: menu_skin::Rgb, alpha: f32) -> Self {
        let side = radius + blur;
        let mut corner = Vec::with_capacity((side * side) as usize);
        for y in 0..side {
            for x in 0..side {
                // The corner's own coordinates run from `blur` pixels outside the
                // shape to `radius` pixels inside it on both axes.
                let (lx, ly) = ((x - blur) as f32, (y - blur) as f32);
                let distance = if lx < radius as f32 && ly < radius as f32 {
                    // Inside the corner's square the edge is the arc itself.
                    let reach = |value: f32| (radius as f32 - value).powi(2);
                    (reach(lx) + reach(ly)).sqrt() - radius as f32
                } else {
                    // Past it, the nearest edge is whichever straight side is nearer.
                    -lx.min(ly)
                };
                corner.push(shadow_pixel(distance, blur, color, alpha));
            }
        }
        // The straight edges only see the distance to one side, so their falloff
        // is one profile: from `blur` pixels inside the shape to `blur` outside.
        let profile = (-blur..=blur)
            .map(|distance| shadow_pixel(distance as f32, blur, color, alpha))
            .collect();
        let body = shadow_pixel(-(blur as f32), blur, color, alpha);
        Self {
            side,
            corner,
            profile,
            body,
        }
    }

    fn at(&self, x: i32, y: i32) -> [u8; 4] {
        self.corner[(y * self.side + x) as usize]
    }
}

fn shadow_tile(radius: i32, blur: i32, color: menu_skin::Rgb, alpha: f32) -> ShadowTile {
    // A reentrant paint (a nested popup) would be refused by a plain borrow, and
    // rendering its own tile then is cheaper than failing to draw.
    SHADOW_TILES
        .with(|tiles| {
            tiles.try_borrow_mut().ok().map(|mut tiles| {
                tiles
                    .entry((radius, blur, color, (alpha * 255.).round() as u8))
                    .or_insert_with(|| ShadowTile::new(radius, blur, color, alpha))
                    .clone()
            })
        })
        .unwrap_or_else(|| ShadowTile::new(radius, blur, color, alpha))
}

/// The shadow's strength `distance` pixels from the shape's edge: half at the
/// edge itself, full `blur` pixels inside it and nothing `blur` pixels outside,
/// with a smoothstep between so no ring shows.
fn shadow_pixel(distance: f32, blur: i32, color: menu_skin::Rgb, alpha: f32) -> [u8; 4] {
    let t = distance / blur.max(1) as f32;
    let coverage = if t <= -1. {
        1.
    } else if t >= 1. {
        0.
    } else {
        let u = (t + 1.) * 0.5;
        1. - u * u * (3. - 2. * u)
    };
    let alpha = coverage * alpha;
    let channel = |value: u8| (f32::from(value) * alpha).round() as u8;
    [
        channel(color[2]),
        channel(color[1]),
        channel(color[0]),
        (alpha * 255.).round() as u8,
    ]
}

/// Writes one premultiplied pixel, ignoring anything outside the window.
fn put(pixels: &mut [u8], width: i32, height: i32, x: i32, y: i32, pixel: [u8; 4]) {
    if x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let at = ((y * width + x) * 4) as usize;
    pixels[at..at + 4].copy_from_slice(&pixel);
}

/// Paints the shadow under the panel as nine slices of one cached corner: the
/// four corners are that tile mirrored, the four straight edges are one profile,
/// and the middle is a flat fill.
pub(super) fn paint_shadow(
    pixels: &mut [u8],
    width: i32,
    height: i32,
    panel: Rect,
    style: menu_skin::PopupStyle,
) {
    let radius = menu_skin::clamp_radius(panel.width(), panel.height(), style.radius);
    let blur = style.shadow_blur;
    if blur <= 0 {
        return;
    }
    let tile = shadow_tile(radius, blur, style.shadow, style.shadow_alpha);
    let side = tile.side;
    let offset = style.shadow_offset;
    // The shape is the panel moved by the shadow's offset, so a shadow that falls
    // below the panel has its top edge clear the panel's by the offset.
    let (left, top) = (panel.left + offset.0, panel.top + offset.1);
    let (right, bottom) = (panel.right + offset.0, panel.bottom + offset.1);
    for (x, y, mirror_x, mirror_y) in [
        (left - blur, top - blur, false, false),
        (right + blur - side, top - blur, true, false),
        (left - blur, bottom + blur - side, false, true),
        (right + blur - side, bottom + blur - side, true, true),
    ] {
        for ty in 0..side {
            for tx in 0..side {
                let sx = if mirror_x { side - 1 - tx } else { tx };
                let sy = if mirror_y { side - 1 - ty } else { ty };
                put(pixels, width, height, x + tx, y + ty, tile.at(sx, sy));
            }
        }
    }
    let (span_left, span_right) = (left + radius, right - radius);
    let (span_top, span_bottom) = (top + radius, bottom - radius);
    for (index, pixel) in tile.profile.iter().enumerate() {
        let distance = index as i32 - blur;
        for x in span_left..span_right {
            put(pixels, width, height, x, top - distance, *pixel);
            put(pixels, width, height, x, bottom + distance, *pixel);
        }
        for y in span_top..span_bottom {
            put(pixels, width, height, left - distance, y, *pixel);
            put(pixels, width, height, right + distance, y, *pixel);
        }
    }
    for y in span_top..span_bottom {
        for x in span_left..span_right {
            put(pixels, width, height, x, y, tile.body);
        }
    }
}

/// Whether a pixel of the panel's box is in one of the four squares its rounded
/// corners bend inside.
fn in_corner(x: i32, y: i32, width: i32, height: i32, radius: i32) -> bool {
    (x < radius || x >= width - radius) && (y < radius || y >= height - radius)
}

/// How much of one corner pixel the panel covers, and how much of it the body
/// inside the border covers. 4×4 supersampling is exact enough for both the arc
/// and a half-pixel ring.
fn corner_coverage(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
    border: f32,
) -> (f32, f32) {
    const SAMPLES: i32 = 4;
    let per_axis = SAMPLES as f32;
    let mut outer = 0;
    let mut inner = 0;
    for sy in 0..SAMPLES {
        for sx in 0..SAMPLES {
            let px = x as f32 + (sx as f32 + 0.5) / per_axis;
            let py = y as f32 + (sy as f32 + 0.5) / per_axis;
            if menu::in_rounded(px, py, width as f32, height as f32, radius as f32) {
                outer += 1;
            }
            // The body is the same rectangle inset by the border on every side.
            if menu::in_rounded(
                px - border,
                py - border,
                (width as f32 - 2. * border).max(0.),
                (height as f32 - 2. * border).max(0.),
                (radius as f32 - border).max(0.),
            ) {
                inner += 1;
            }
        }
    }
    let total = (SAMPLES * SAMPLES) as f32;
    (outer as f32 / total, inner as f32 / total)
}

/// Paints the panel's body, its border and its antialiased corners over the
/// shadow, and returns the alpha each pixel of the panel's box wants.
pub(super) fn paint_panel(
    pixels: &mut [u8],
    width: i32,
    panel: Rect,
    style: menu_skin::PopupStyle,
) -> Vec<u8> {
    let (pw, ph) = (panel.width(), panel.height());
    let radius = menu_skin::clamp_radius(pw, ph, style.radius);
    let mut mask = vec![0u8; (pw * ph).max(0) as usize];
    for y in 0..ph {
        for x in 0..pw {
            let (color, alpha) = if x >= radius && x < pw - radius && y >= radius && y < ph - radius
            {
                // The flat body is most of the panel, and nothing bends there.
                (style.fill, 1.0)
            } else if in_corner(x, y, pw, ph, radius) {
                let (outer, inner) = corner_coverage(x, y, pw, ph, radius, style.border);
                if outer <= 0. {
                    // The panel does not reach this pixel; the shadow stays.
                    continue;
                }
                (
                    menu_skin::mix(style.border_color, style.fill, inner / outer),
                    outer,
                )
            } else {
                // Along a straight edge a half-pixel border is half a pixel of
                // coverage on the outermost column or row, which this blend is.
                let from_edge = x.min(y).min(pw - 1 - x).min(ph - 1 - y) as f32;
                let weight = (style.border - from_edge).clamp(0., 1.);
                (menu_skin::mix(style.fill, style.border_color, weight), 1.0)
            };
            let at = (((panel.top + y) * width + panel.left + x) * 4) as usize;
            // The panel goes over the shadow this pixel already holds, both
            // premultiplied, so the corners blend into the shadow instead of
            // stepping out of it.
            let over = |channel: u8, under: u8| {
                (f32::from(channel) * alpha + f32::from(under) * (1. - alpha))
                    .round()
                    .clamp(0., 255.) as u8
            };
            let underneath = f32::from(pixels[at + 3]) / 255.;
            pixels[at] = over(color[2], pixels[at]);
            pixels[at + 1] = over(color[1], pixels[at + 1]);
            pixels[at + 2] = over(color[0], pixels[at + 2]);
            pixels[at + 3] = ((alpha + underneath * (1. - alpha)) * 255.).round() as u8;
            mask[(y * pw + x) as usize] = (alpha * 255.).round() as u8;
        }
    }
    mask
}

/// A layered window lets clicks through wherever alpha is zero, so every pixel of
/// the panel's bounding rectangle — including the notches either side of a rounded
/// corner — keeps at least one step of alpha. Raising alpha never changes what a
/// pixel looks like: a premultiplied color at 1/255 composites at a quarter of one
/// percent over the desktop.
pub(super) fn guard_alpha(pixels: &mut [u8], width: i32, panel: Rect, mask: &[u8], area: Rect) {
    let left = area.left.max(panel.left);
    let top = area.top.max(panel.top);
    let right = area.right.min(panel.right);
    let bottom = area.bottom.min(panel.bottom);
    for y in top..bottom {
        for x in left..right {
            let at = ((y * width + x) * 4) as usize;
            let wanted = mask[((y - panel.top) * panel.width() + (x - panel.left)) as usize];
            pixels[at + 3] = pixels[at + 3].max(wanted).max(1);
        }
    }
}

/// Runs `paint` with GDI clipped to the panel's opaque body, so a row fill never
/// squares off a rounded corner or covers the border. The inset keeps the clip
/// clear of the antialiased band the CPU raster painted, which is invisible
/// because no row's highlight reaches that far.
///
/// # Safety
/// `dc` is a live DC whose origin is the popup window's top-left corner.
pub(super) unsafe fn clip_to_panel(
    dc: HDC,
    panel: Rect,
    radius: i32,
    inset: i32,
    paint: impl FnOnce(),
) {
    let inner = (radius - inset).max(0);
    // SAFETY: Both calls create their own GDI object from plain coordinates.
    let region = unsafe {
        CreateRoundRectRgn(
            panel.left + inset,
            panel.top + inset,
            panel.right - inset + 1,
            panel.bottom - inset + 1,
            2 * inner,
            2 * inner,
        )
    };
    if region.is_null() {
        paint();
        return;
    }
    // SAFETY: The DC is live and the region was just created for this call.
    unsafe { SelectClipRgn(dc, region) };
    paint();
    // SAFETY: The region is detached before it is deleted, so the DC keeps no
    // reference to a freed object.
    unsafe {
        SelectClipRgn(dc, null_mut());
        DeleteObject(region);
    }
}

/// Converts a view rectangle into the Win32 rectangle GDI and the upload take.
pub(super) fn window_rect(rect: Rect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One raster pass exactly as `paint_all` runs it, over a window of
    /// `panel` plus the shadow's outset on every side.
    fn paint(panel: Rect) -> (Vec<u8>, Vec<u8>, i32, i32) {
        let style = menu_skin::PopupStyle::new(menu_skin::menu_palette(true, None, None), 96);
        let width = panel.right + style.outset();
        let height = panel.bottom + style.outset();
        let mut pixels = vec![0_u8; (width * height * 4) as usize];
        paint_shadow(&mut pixels, width, height, panel, style);
        let mask = paint_panel(&mut pixels, width, panel, style);
        let area = Rect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        guard_alpha(&mut pixels, width, panel, &mask, area);
        (pixels, mask, width, height)
    }

    /// A layered window passes a click through wherever alpha is zero, so every
    /// pixel of the panel's box has to catch the pointer — including the notches
    /// either side of a rounded corner, which the raster itself leaves empty.
    #[test]
    fn every_pixel_of_the_panel_catches_the_pointer() {
        let outset = menu_skin::popup_outset(96);
        let panel = Rect {
            left: outset,
            top: outset,
            right: outset + 180,
            bottom: outset + 120,
        };
        let (pixels, mask, width, _) = paint(panel);
        let alpha = |x: i32, y: i32| pixels[((y * width + x) * 4 + 3) as usize];
        for y in panel.top..panel.bottom {
            for x in panel.left..panel.right {
                assert!(alpha(x, y) >= 1, "({x}, {y}) would let a click through");
            }
        }
        // The body is fully opaque and the corner's first pixel asks for nothing;
        // the guard gives it one anyway.
        let middle = (
            panel.left + panel.width() / 2,
            panel.top + panel.height() / 2,
        );
        assert_eq!(alpha(middle.0, middle.1), 255);
        assert_eq!(mask[0], 0);
        assert!(alpha(panel.left, panel.top) >= 1);
    }

    /// The guard stops at the panel's box: outside it the shadow's own alpha
    /// decides, and the far corner of the window stays click-through.
    #[test]
    fn the_shadow_ring_is_left_as_painted() {
        let outset = menu_skin::popup_outset(96);
        let panel = Rect {
            left: outset,
            top: outset,
            right: outset + 180,
            bottom: outset + 120,
        };
        let style = menu_skin::PopupStyle::new(menu_skin::menu_palette(true, None, None), 96);
        let width = panel.right + style.outset();
        let height = panel.bottom + style.outset();
        let mut pixels = vec![0_u8; (width * height * 4) as usize];
        paint_shadow(&mut pixels, width, height, panel, style);
        let before: Vec<u8> = (0..width * height)
            .map(|at| pixels[(at * 4 + 3) as usize])
            .collect();
        let mask = paint_panel(&mut pixels, width, panel, style);
        let area = Rect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        guard_alpha(&mut pixels, width, panel, &mask, area);
        for y in 0..height {
            for x in 0..width {
                let inside =
                    x >= panel.left && x < panel.right && y >= panel.top && y < panel.bottom;
                let at = (y * width + x) as usize;
                if !inside {
                    assert_eq!(
                        pixels[at * 4 + 3],
                        before[at],
                        "the guard reached past the panel at ({x}, {y})"
                    );
                }
            }
        }
        assert_eq!(pixels[3], 0, "the window's far corner stays transparent");
    }
}
