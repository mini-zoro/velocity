//! Native Linux platform backend built on `winit` 0.30 (Wayland + X11) with
//! `raw-window-handle` 0.6 surface ownership, self-drawn menus, and desktop services.
mod input;
mod menu;
mod model;
pub(crate) mod shell;
mod trash;

use crate::memory_guard;
use crate::requests::{ContextRequest, MenuCommand, OpenHost, WindowTitle, open_target};
use crate::{
    AppHandler, Appearance, Command, CursorShape, DisplayStatus, DragImage, FrameContext,
    FrameReason, MenuEntry, MouseEvent, MouseKind, Point, Presentation, PromptActivity, Rect,
    ScrollEvent, Size, TextInput, WindowKind, WindowOptions, accessibility, anchored_window_frame,
    clamp_window_frame,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle,
    WindowHandle as RawBorrowedWindow,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::c_void,
    fmt,
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    keyboard::ModifiersState,
    monitor::MonitorHandle,
    platform::{
        wayland::{ActiveEventLoopExtWayland, WindowAttributesExtWayland},
        x11::{WindowAttributesExtX11, WindowType},
    },
    window::{Fullscreen, Theme, Window, WindowId},
};

const IDLE_PERIOD: Duration = Duration::from_millis(100);

thread_local! {
    pub(super) static LAST_PROMPT_INPUT: Cell<Option<Instant>> = const { Cell::new(None) };
    static PROMPT_FOREGROUND_SINCE: Cell<Option<Instant>> = const { Cell::new(None) };
}

type Factory = Box<dyn FnMut() -> Result<(WindowOptions, Box<dyn AppHandler>), String>>;
type TitleTheme = (Option<Appearance>, Option<[f32; 4]>, Option<[f32; 4]>);

/// Event-loop-owned display connection (`Send + Sync + 'static`) passed to `wgpu::InstanceDescriptor`
/// so both Vulkan and the GLES/EGL fallback share the active Wayland or X11 connection.
#[derive(Clone, Debug)]
pub struct DisplayConnection(OwnedDisplayHandle);

impl HasDisplayHandle for DisplayConnection {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.0.display_handle()
    }
}

/// Retained native window handle stored inside `vel-render::Renderer` after `wgpu::Surface`
/// so the underlying X11/Wayland surface outlives swapchain destruction without forming an
/// `Rc` cycle back through `Host -> App -> Renderer`.
#[derive(Clone)]
pub struct SurfaceWindow {
    window: Arc<Window>,
    host: Weak<Host>,
}

impl fmt::Debug for SurfaceWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceWindow")
            .field("window_id", &self.window.id())
            .finish()
    }
}

impl SurfaceWindow {
    /// Current physical framebuffer dimensions reported by the native window.
    pub fn physical_size(&self) -> [u32; 2] {
        let size = self.window.inner_size();
        [size.width, size.height]
    }

    /// Schedules a coalesced monotonic redraw deadline (used while async font fallbacks settle).
    pub fn request_frame_at(&self, deadline: Instant) {
        if let Some(host) = self.host.upgrade() {
            host.frames.borrow_mut().at(deadline);
        }
    }
}

impl HasWindowHandle for SurfaceWindow {
    fn window_handle(&self) -> Result<RawBorrowedWindow<'_>, HandleError> {
        self.window.window_handle()
    }
}

impl HasDisplayHandle for SurfaceWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.window.display_handle()
    }
}

/// Main-thread handle to a Linux editor window (or retained closed-window template).
#[derive(Clone)]
pub struct WindowHandle(Rc<Host>);

impl fmt::Debug for WindowHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowHandle")
            .field("id", &self.0.id)
            .field("window_id", &self.0.window_id.get())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl HasWindowHandle for WindowHandle {
    fn window_handle(&self) -> Result<RawBorrowedWindow<'_>, HandleError> {
        if self.is_closed() {
            return Err(HandleError::Unavailable);
        }
        let guard = self.0.window.borrow();
        let window = guard.as_ref().ok_or(HandleError::Unavailable)?;
        let raw = window.window_handle()?.as_raw();
        // SAFETY: `&self` keeps `Host` and its `Arc<Window>` alive on this UI thread for
        // the lifetime of the returned `WindowHandle<'_>`.
        Ok(unsafe { RawBorrowedWindow::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for WindowHandle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        if self.is_closed() {
            return Err(HandleError::Unavailable);
        }
        let guard = self.0.window.borrow();
        let window = guard.as_ref().ok_or(HandleError::Unavailable)?;
        let raw = window.display_handle()?.as_raw();
        // SAFETY: `&self` keeps `Host` and its `Arc<Window>` alive on this UI thread for
        // the lifetime of the returned `DisplayHandle<'_>`.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

impl WindowHandle {
    /// Extracts a cycle-free [`SurfaceWindow`] that keeps the native surface alive until dropped.
    pub fn surface_window(&self) -> Result<SurfaceWindow, String> {
        if self.is_closed() {
            return Err("native Linux window is closed".into());
        }
        let window = self
            .0
            .window
            .borrow()
            .clone()
            .ok_or_else(|| "native Linux window is unavailable".to_owned())?;
        Ok(SurfaceWindow {
            window,
            host: Rc::downgrade(&self.0),
        })
    }

    /// Returns the event loop's owned display connection for `wgpu::InstanceDescriptor`.
    pub fn display_connection(&self) -> Option<DisplayConnection> {
        let runtime = self.0.runtime.upgrade()?;
        runtime
            .display
            .borrow()
            .as_ref()
            .cloned()
            .map(DisplayConnection)
    }

    /// Wayland compositors disallow arbitrary floating top-level cursor windows; no-op on Linux.
    pub fn load_drag_image(&self, _image: &DragImage, _grab_offset: Point) {}

    /// Floating drag image movement; no-op on Linux.
    pub fn move_drag_image(&self, _screen_point: Point) {}

    /// Pointer coordinates follow delivered window events rather than asynchronous polling.
    pub fn pointer_screen_location(&self) -> Option<(Point, f64)> {
        None
    }

    /// Hides any loaded floating drag image; no-op on Linux.
    pub fn hide_drag_image(&self) {}

    /// Hit-tests live Velocity windows in known screen coordinates (supported on X11).
    pub fn screen_window_at(&self, point: Point) -> Option<usize> {
        let runtime = self.0.runtime.upgrade()?;
        let windows = runtime.windows.borrow();
        windows
            .iter()
            .rev()
            .filter(|host| host.ready.get() && !host.closing.get() && host.is_drawable())
            .find(|host| {
                host.normal_frame.get().is_some_and(|frame| {
                    point.x >= frame.x
                        && point.x < frame.x + frame.width
                        && point.y >= frame.y
                        && point.y < frame.y + frame.height
                })
            })
            .and_then(|host| host.handle().native_window_id())
    }

    /// Opaque window identifier unique across live native windows in this process.
    pub fn native_window_id(&self) -> Option<usize> {
        if self.is_closed() {
            return None;
        }
        self.0.window_id.get().map(|id| u64::from(id) as usize)
    }

    /// Sorted list of installed system font families.
    pub fn font_families(&self) -> Vec<String> {
        crate::fonts::font_families()
    }

    /// Hides the mouse cursor over this focused window until the next pointer motion.
    pub fn hide_pointer_until_motion(&self) {
        if self.is_focused()
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            self.0.pointer_hidden.set(true);
            window.set_cursor_visible(false);
        }
    }

    /// Overlay scrollbars are the default on Linux.
    pub fn prefers_overlay_scrollers(&self) -> bool {
        true
    }

    /// Last known non-maximized/non-fullscreen outer frame in physical desktop pixels.
    pub fn frame(&self) -> Option<Rect> {
        self.0.normal_frame.get()
    }

    /// Restores a saved outer frame, clamped to current monitor bounds.
    pub fn restore_frame(&self, frame: Rect) {
        let Some(window) = self.0.window.borrow().clone() else {
            return;
        };
        let monitors = self.0.monitor_rects(&window);
        let clamped = if monitors.is_empty() {
            if ![frame.x, frame.y, frame.width, frame.height]
                .into_iter()
                .all(f64::is_finite)
                || frame.width <= 0.
                || frame.height <= 0.
            {
                return;
            }
            frame
        } else {
            let Some(c) = clamp_window_frame(frame, &monitors) else {
                return;
            };
            c
        };
        window.set_outer_position(PhysicalPosition::new(
            clamped.x.round() as i32,
            clamped.y.round() as i32,
        ));
        let _ = window.request_inner_size(PhysicalSize::new(
            clamped.width.round().max(1.) as u32,
            clamped.height.round().max(1.) as u32,
        ));
        self.0.normal_frame.set(Some(clamped));
    }

    /// True when this handle belongs to a closed window or the retired windowless template.
    pub fn is_closed(&self) -> bool {
        self.0.closing.get() || self.0.window.borrow().is_none()
    }

    /// Converts a logical client point into physical desktop coordinates (available on X11).
    pub fn screen_point(&self, point: Point) -> Option<Point> {
        if self.is_closed() {
            return None;
        }
        let guard = self.0.window.borrow();
        let window = guard.as_ref()?;
        let inner = window.inner_position().ok()?;
        let scale = self.scale_factor();
        Some(Point {
            x: f64::from(inner.x) + point.x * scale,
            y: f64::from(inner.y) + point.y * scale,
        })
    }

    /// Offsets a physical desktop point by a logical client delta.
    pub fn screen_point_offset(&self, screen: Point, offset: Point) -> Point {
        let scale = self.scale_factor();
        Point {
            x: screen.x + offset.x * scale,
            y: screen.y + offset.y * scale,
        }
    }

    /// Moves the window on X11 so `local` aligns with `desired` in physical desktop coordinates.
    pub fn position_content_point(&self, local: Point, desired: Point) {
        let Some(current) = self.screen_point(local) else {
            return;
        };
        let Some(window) = self.0.window.borrow().clone() else {
            return;
        };
        let Ok(outer) = window.outer_position() else {
            return;
        };
        let outer_size = window.outer_size();
        let frame = Rect {
            x: f64::from(outer.x),
            y: f64::from(outer.y),
            width: f64::from(outer_size.width.max(1)),
            height: f64::from(outer_size.height.max(1)),
        };
        let work_area = window.current_monitor().map(|m| monitor_rect(&m));
        let placed = anchored_window_frame(frame, current, desired, work_area);
        window.set_outer_position(PhysicalPosition::new(
            placed.x.round() as i32,
            placed.y.round() as i32,
        ));
    }

    /// System recent-document hook (no-op on Linux to avoid concurrent XBEL races).
    pub fn system_recent_document(&self, _path: Option<&Path>) {}

    /// Updates the minimum logical content area.
    pub fn set_minimum_content_size(&self, size: Size) {
        self.0.minimum_size.set(size);
        if let Some(window) = self.0.window.borrow().as_ref() {
            if size.width > 0. && size.height > 0. {
                window.set_min_inner_size(Some(LogicalSize::new(size.width, size.height)));
            } else {
                window.set_min_inner_size(None::<LogicalSize<f64>>);
            }
        }
    }

    /// Registers a fallback factory used to open a window after every window has closed.
    pub fn set_window_factory(
        &self,
        factory: impl FnMut() -> Result<(WindowOptions, Box<dyn AppHandler>), String> + 'static,
    ) {
        if let Some(runtime) = self.0.runtime.upgrade() {
            runtime.factory.replace(Some(Box::new(factory)));
        }
    }

    /// Creates a new top-level editor or utility window on the running event loop.
    pub fn new_window(&self, options: WindowOptions, app: impl AppHandler) -> Result<Self, String> {
        let runtime = self
            .0
            .runtime
            .upgrade()
            .ok_or("native event loop has stopped")?;
        runtime.launch(options, Box::new(app))
    }

    /// Requests user-approved window close (`AppHandler::on_window_close_requested`).
    pub fn request_close(&self) {
        self.0.enqueue(Event::Close);
    }

    /// Marks this window for immediate teardown without a second close confirmation.
    pub fn close(&self) {
        self.0.closing.set(true);
    }

    /// Requests application-wide quit confirmation across all live windows.
    pub fn request_app_quit(&self) {
        if let Some(runtime) = self.0.runtime.upgrade() {
            runtime.quit_requested.set(true);
        }
    }

    /// Cycles focus across open editor windows that carry a menu bar.
    pub fn cycle_editor_window(&self, forward: bool) {
        let Some(runtime) = self.0.runtime.upgrade() else {
            return;
        };
        let target = {
            let windows = runtime.windows.borrow();
            let editors: Vec<_> = windows
                .iter()
                .filter(|host| host.ready.get() && !host.closing.get() && host.has_menu_bar())
                .collect();
            editors
                .iter()
                .position(|host| host.id == self.0.id)
                .and_then(|at| {
                    let count = editors.len();
                    (count > 1).then(|| {
                        let offset = if forward { 1 } else { count - 1 };
                        WindowHandle(Rc::clone(editors[(at + offset) % count]))
                    })
                })
        };
        if let Some(target) = target {
            target.focus();
        }
    }

    /// Enqueues a named command on this window.
    pub fn dispatch_named_command(&self, name: &str, args: &str) {
        self.0
            .enqueue(Event::Named(menu::Action::Named(MenuCommand {
                name: name.into(),
                args: args.into(),
            })));
    }

    /// Unminimizes and requests input focus for this window.
    pub fn focus(&self) {
        if !self.is_closed()
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            if window.is_minimized() == Some(true) {
                window.set_minimized(false);
                self.0.minimized.set(false);
            }
            window.focus_window();
        }
    }

    /// Minimizes this top-level window.
    pub fn minimize(&self) {
        if !self.is_closed()
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            window.set_minimized(true);
        }
    }

    /// Toggles maximized state when not in borderless fullscreen.
    pub fn zoom(&self) {
        if !self.is_closed()
            && !self.is_full_screen()
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            window.set_maximized(!window.is_maximized());
        }
    }

    /// True when the window is currently in borderless fullscreen mode.
    pub fn is_full_screen(&self) -> bool {
        self.0.fullscreen.get()
    }

    /// Toggles borderless fullscreen on the current monitor.
    pub fn toggle_full_screen(&self) {
        self.toggle_full_screen_with_mode(false);
    }

    /// Toggles borderless fullscreen (`simple` shares the same borderless monitor mode on Linux).
    pub fn toggle_full_screen_with_mode(&self, _simple: bool) {
        if self.is_closed() {
            return;
        }
        self.0.close_menu();
        if let Some(window) = self.0.window.borrow().as_ref() {
            let enter = !self.0.fullscreen.get();
            window.set_fullscreen(enter.then_some(Fullscreen::Borderless(None)));
            self.0.fullscreen.set(enter);
            self.0.request(FrameReason::Resize);
        }
    }

    /// Vulkan/GLES FIFO presentation does not expose Metal drawable sequences.
    pub fn last_acquired_drawable(&self) -> Option<u64> {
        None
    }

    /// Effective light or dark appearance observed for this window.
    pub fn appearance(&self) -> Appearance {
        self.0.appearance.get()
    }

    /// True when the window is shown, unminimized, and not compositor-occluded.
    pub fn is_visible(&self) -> bool {
        self.0.is_drawable()
    }

    /// True when this window currently holds native keyboard focus.
    pub fn is_focused(&self) -> bool {
        !self.is_closed() && self.0.focused.get()
    }

    /// Caret blinks only in a drawable, focused editor window.
    pub fn caret_is_active(&self) -> bool {
        self.0.is_drawable() && self.is_focused()
    }

    /// Time between caret inversions.
    pub fn caret_blink_interval(&self) -> Option<Duration> {
        Some(crate::DEFAULT_CARET_BLINK_INTERVAL)
    }

    /// Updates the menu model used by the Alt/F10 self-drawn menu bar.
    pub fn set_menu(&self, entries: &[MenuEntry]) {
        if self.0.menu_entries.borrow().as_slice() != entries {
            self.0.menu_entries.replace(entries.to_vec());
        }
    }

    /// Queues a self-drawn context popup anchored at the most recent mouse press.
    pub fn show_context_menu(&self, entries: &[MenuEntry]) -> bool {
        self.0.context.borrow_mut().request(entries)
    }

    /// Clears the retained click origin and any queued popup that has not begun tracking.
    pub fn cancel_context_menu(&self) {
        self.0.context.borrow_mut().cancel();
    }

    /// Moves `path` to the FreeDesktop Trash without an `unlink` fallback.
    pub fn trash_file(&self, path: &Path) -> Result<(), String> {
        trash::trash_file(path)
    }

    /// Highlights `path` in the desktop file manager via `FileManager1` (or `xdg-open` parent).
    pub fn reveal_file(&self, path: &Path) -> Result<(), String> {
        shell::reveal_file(path)
    }

    /// Opens `path` in the desktop file manager via `xdg-open`.
    pub fn show_directory(&self, path: &Path) -> Result<(), String> {
        shell::show_directory(path)
    }

    pub(crate) fn open_local_html(&self, path: &Path) -> bool {
        shell::open_local_html(path)
    }

    /// Opens an HTTP(S) URL in the default browser via `xdg-open`.
    pub fn open_url(&self, url: &str) -> Result<(), String> {
        shell::open_url(url)
    }

    /// Opens a multi-file chooser dialog via `rfd`.
    pub fn open_files(&self) -> Vec<PathBuf> {
        shell::open_files()
    }

    /// Opens a folder chooser dialog via `rfd`.
    pub fn open_directory(&self) -> Option<PathBuf> {
        shell::open_directory()
    }

    /// Opens a save-file chooser dialog with an optional suggested filename.
    pub fn save_file(&self, suggested: &str) -> Option<PathBuf> {
        self.save_file_in(suggested, None, None)
    }

    /// Opens a save-file chooser dialog with an optional directory and title captions.
    pub fn save_file_in(
        &self,
        suggested: &str,
        directory: Option<&Path>,
        captions: Option<(&str, &str)>,
    ) -> Option<PathBuf> {
        shell::save_file_in(suggested, directory, captions)
    }

    /// Requests `AppHandler::on_idle_prompt` after the current frame/input turn completes.
    pub fn request_idle_prompt(&self) {
        self.0.idle_prompt.set(true);
    }

    /// Snapshot of current window/input activity for non-intrusive idle prompts.
    pub fn prompt_activity(&self) -> PromptActivity {
        if self.is_closed() {
            return PromptActivity::default();
        }
        let focused = self.is_focused();
        PromptActivity {
            active: focused,
            key: focused,
            visible: self.is_visible(),
            ime: self.0.ime.borrow().active()
                || self
                    .0
                    .runtime
                    .upgrade()
                    .is_some_and(|rt| rt.windows.borrow().iter().any(|h| h.ime.borrow().active())),
            mouse: self.0.pressed.get() != 0,
            modal: self.0.menu_open(),
            foreground_since: PROMPT_FOREGROUND_SINCE.get(),
            last_input: LAST_PROMPT_INPUT.get(),
        }
    }

    /// Presents a modal alert dialog and returns the 0-based selected button index.
    pub fn alert(
        &self,
        message: &str,
        detail: &str,
        buttons: &[&str],
        cancel: Option<usize>,
        destructive: Option<usize>,
    ) -> usize {
        self.0.close_menu();
        shell::alert(message, detail, buttons, cancel, destructive)
    }

    /// Current display/occlusion status for this window.
    pub fn display_status(&self) -> DisplayStatus {
        DisplayStatus {
            window_occluded: !self.0.is_drawable(),
            ..crate::display_status()
        }
    }

    /// Marks the next refresh-paced tick dirty.
    pub fn request_frame(&self) {
        self.0.request(FrameReason::DisplayLink);
    }

    /// Schedules a coalesced one-shot redraw deadline.
    pub fn request_frame_at(&self, deadline: Instant) {
        self.0.frames.borrow_mut().at(deadline);
    }

    /// Enables or disables continuous refresh-paced animation ticks.
    pub fn set_animating(&self, active: bool) {
        self.0.frames.borrow_mut().animate(active);
    }

    /// Applies the requested light/dark window theme hint and updates self-drawn menu colors.
    pub fn set_title_bar_theme(
        &self,
        appearance: Option<Appearance>,
        background: Option<[f32; 4]>,
        accent: Option<[f32; 4]>,
    ) {
        let theme = (appearance, background, accent);
        if self.0.title_theme.replace(theme) != theme
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            window.set_theme(appearance.map(|a| match a {
                Appearance::Dark => Theme::Dark,
                Appearance::Light => Theme::Light,
            }));
        }
    }

    /// Updates the native window title, deduplicating identical strings.
    pub fn set_title(&self, title: &str) {
        if !self.is_closed()
            && self.0.title.borrow_mut().update(title)
            && let Some(window) = self.0.window.borrow().as_ref()
        {
            window.set_title(title);
        }
    }

    /// Logical-to-physical pixel scale factor for this window.
    pub fn scale_factor(&self) -> f64 {
        self.0.scale.get()
    }

    /// Current logical client size in points.
    pub fn content_size(&self) -> Size {
        self.0.size.get()
    }

    /// Current monitor's reported refresh rate in Hz, or 60 Hz when unknown.
    pub fn maximum_frames_per_second(&self) -> f32 {
        self.0.refresh.get() as f32
    }

    /// Linux uses Vulkan/GLES via `raw-window-handle`, never a `CAMetalLayer`.
    pub fn metal_layer_ptr(&self) -> *mut c_void {
        std::ptr::null_mut()
    }

    /// Vulkan/GLES FIFO presentation does not emit Metal scanout observations.
    pub fn take_presentations(&self) -> Vec<Presentation> {
        Vec::new()
    }

    /// Reads plain UTF-8 text from the X11 or Wayland clipboard.
    pub fn clipboard_text(&self) -> Option<String> {
        shell::clipboard_text()
    }

    /// Writes plain UTF-8 text to the X11 or Wayland clipboard.
    pub fn set_clipboard_text(&self, text: &str) -> bool {
        shell::set_clipboard_text(text)
    }

    pub(crate) fn write_clipboard_html(&self, html: &str, plain_text: &str) -> bool {
        shell::write_clipboard_html(html, plain_text)
    }

    /// Marks the IME candidate cursor rectangle dirty for the next flush.
    pub fn invalidate_character_coordinates(&self) {
        self.0.ime_anchor_dirty.set(true);
    }

    /// Resets any active native IME preedit after the app clears its marked text.
    pub fn discard_marked_text(&self) {
        self.0.ime_discard_pending.set(true);
    }

    /// Taskbar build progress indicator compatibility stub (no standard X11/Wayland protocol).
    pub fn set_taskbar_build_active(&self, _active: bool) {}

    /// Immediately terminates the event loop without confirmation.
    pub fn quit(&self) {
        if let Some(runtime) = self.0.runtime.upgrade() {
            runtime.stop.set(true);
        }
    }
}

enum Event {
    Text(TextInput),
    Command(Command),
    Mouse(MouseEvent, Option<crate::menu_view::Point>),
    Scroll(ScrollEvent),
    Named(menu::Action),
    Resize,
    Moved,
    Appearance,
    Preferences,
    FocusLost,
    Open(Vec<PathBuf>),
    Close,
}

struct Host {
    id: u64,
    epoch: Instant,
    runtime: Weak<Runtime>,
    window: RefCell<Option<Arc<Window>>>,
    window_id: Cell<Option<WindowId>>,
    app: RefCell<Option<Box<dyn AppHandler>>>,
    events: RefCell<VecDeque<Event>>,
    ready: Cell<bool>,
    closing: Cell<bool>,
    visible: Cell<bool>,
    minimized: Cell<bool>,
    occluded: Cell<bool>,
    focused: Cell<bool>,
    fullscreen: Cell<bool>,
    size: Cell<Size>,
    scale: Cell<f64>,
    refresh: Cell<u32>,
    frames: RefCell<model::Frames>,
    idle_at: Cell<Instant>,
    idle_prompt: Cell<bool>,
    first_present: Cell<bool>,
    title: RefCell<WindowTitle>,
    normal_frame: Cell<Option<Rect>>,
    minimum_size: Cell<Size>,
    appearance: Cell<Appearance>,
    title_theme: Cell<TitleTheme>,
    menu_entries: RefCell<Vec<MenuEntry>>,
    menu_session: RefCell<Option<menu::MenuSession>>,
    bar_last: Cell<usize>,
    bare_alt: Cell<bool>,
    context: RefCell<ContextRequest<crate::menu_view::Point>>,
    clicks: RefCell<model::Clicks>,
    pressed: Cell<u8>,
    cursor: Cell<Point>,
    physical_cursor: Cell<(i32, i32)>,
    cursor_shape: Cell<CursorShape>,
    pointer_hidden: Cell<bool>,
    modifiers_state: Cell<ModifiersState>,
    sides: Cell<model::ModifierSides>,
    ime: RefCell<model::ImeState>,
    ime_allowed: Cell<bool>,
    ime_anchor_dirty: Cell<bool>,
    ime_discard_pending: Cell<bool>,
    ime_discarding: Cell<bool>,
}

impl Host {
    #[allow(clippy::too_many_arguments)]
    fn new(
        runtime: &Rc<Runtime>,
        window: Arc<Window>,
        size: Size,
        scale: f64,
        refresh: u32,
        appearance: Appearance,
        title: String,
        app: Box<dyn AppHandler>,
    ) -> Rc<Self> {
        let id = runtime.next_id.get();
        runtime.next_id.set(id + 1);
        let wid = window.id();
        let normal_frame = outer_rect_of(&window);
        Rc::new(Self {
            id,
            epoch: runtime.epoch,
            runtime: Rc::downgrade(runtime),
            window: RefCell::new(Some(window)),
            window_id: Cell::new(Some(wid)),
            app: RefCell::new(Some(app)),
            events: RefCell::new(VecDeque::new()),
            ready: Cell::new(false),
            closing: Cell::new(false),
            visible: Cell::new(false),
            minimized: Cell::new(false),
            occluded: Cell::new(false),
            focused: Cell::new(false),
            fullscreen: Cell::new(false),
            size: Cell::new(size),
            scale: Cell::new(scale),
            refresh: Cell::new(refresh),
            frames: RefCell::new(model::Frames::default()),
            idle_at: Cell::new(Instant::now()),
            idle_prompt: Cell::new(false),
            first_present: Cell::new(true),
            title: RefCell::new(WindowTitle::new(title)),
            normal_frame: Cell::new(normal_frame),
            minimum_size: Cell::new(Size::default()),
            appearance: Cell::new(appearance),
            title_theme: Cell::new((None, None, None)),
            menu_entries: RefCell::new(Vec::new()),
            menu_session: RefCell::new(None),
            bar_last: Cell::new(0),
            bare_alt: Cell::new(false),
            context: RefCell::new(ContextRequest::default()),
            clicks: RefCell::new(model::Clicks::default()),
            pressed: Cell::new(0),
            cursor: Cell::new(Point::default()),
            physical_cursor: Cell::new((0, 0)),
            cursor_shape: Cell::new(CursorShape::Arrow),
            pointer_hidden: Cell::new(false),
            modifiers_state: Cell::new(ModifiersState::empty()),
            sides: Cell::new(model::ModifierSides::default()),
            ime: RefCell::new(model::ImeState::default()),
            ime_allowed: Cell::new(true),
            ime_anchor_dirty: Cell::new(false),
            ime_discard_pending: Cell::new(false),
            ime_discarding: Cell::new(false),
        })
    }

    fn handle(self: &Rc<Self>) -> WindowHandle {
        WindowHandle(Rc::clone(self))
    }

    fn timestamp_seconds(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.epoch).as_secs_f64()
    }

    fn enqueue(&self, event: Event) {
        if self.closing.get() {
            return;
        }
        let mut events = self.events.borrow_mut();
        match event {
            Event::Resize if matches!(events.back(), Some(Event::Resize)) => {}
            Event::Open(paths) => {
                if paths.is_empty() {
                    return;
                }
                if let Some(Event::Open(existing)) = events.back_mut() {
                    existing.extend(paths);
                    return;
                }
                events.push_back(Event::Open(paths));
            }
            other => events.push_back(other),
        }
    }

    fn request(&self, reason: FrameReason) {
        self.frames.borrow_mut().request(reason);
    }

    fn is_drawable(&self) -> bool {
        self.window.borrow().is_some()
            && self.visible.get()
            && !self.minimized.get()
            && !self.occluded.get()
    }

    fn has_menu_bar(&self) -> bool {
        self.menu_entries
            .borrow()
            .iter()
            .any(|e| !e.children.is_empty())
    }

    fn menu_open(&self) -> bool {
        self.menu_session.borrow().is_some()
    }

    fn close_menu(&self) {
        if let Some(session) = self.menu_session.borrow_mut().take()
            && let Some(last) = session.bar_last_index()
        {
            self.bar_last.set(last);
        }
    }

    fn work_area_px(&self) -> crate::menu_view::Rect {
        if let Some(window) = self.window.borrow().as_ref()
            && let Some(monitor) = window
                .current_monitor()
                .or_else(|| window.primary_monitor())
        {
            let pos = monitor.position();
            let size = monitor.size();
            return crate::menu_view::Rect {
                left: pos.x,
                top: pos.y,
                right: pos.x.saturating_add(size.width as i32),
                bottom: pos.y.saturating_add(size.height as i32),
            };
        }
        let phys_w = model::pixels(self.size.get().width, self.scale.get()).max(800);
        let phys_h = model::pixels(self.size.get().height, self.scale.get()).max(600);
        crate::menu_view::Rect {
            left: 0,
            top: 0,
            right: phys_w.max(1920),
            bottom: phys_h.max(1080),
        }
    }

    fn toggle_menu_bar(&self, event_loop: &ActiveEventLoop, initial_dropdown: Option<usize>) {
        if self.menu_open() && initial_dropdown.is_none() {
            self.close_menu();
            return;
        }
        self.close_menu();
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let Some(window) = self.window.borrow().clone() else {
            return;
        };
        let entries = self.menu_entries.borrow().clone();
        if entries.is_empty() {
            return;
        }
        let Ok(app_slot) = self.app.try_borrow() else {
            return;
        };
        let Some(app) = app_slot.as_deref() else {
            return;
        };
        let origin = window
            .inner_position()
            .or_else(|_| window.outer_position())
            .map(|p| crate::menu_view::Point { x: p.x, y: p.y })
            .unwrap_or(crate::menu_view::Point { x: 0, y: 0 });
        let parent_width = window.inner_size().width as i32;
        let dpi = model::dpi_for_scale(self.scale.get());
        let palette =
            menu::MenuSession::menu_palette_for(self.appearance.get(), self.title_theme.get());
        let mut painter = runtime.painter();
        let session = menu::MenuSession::open_bar(
            event_loop,
            &mut painter,
            &entries,
            app,
            origin,
            parent_width,
            self.work_area_px(),
            dpi,
            palette,
            initial_dropdown,
            self.bar_last.get(),
        );
        drop(app_slot);
        *self.menu_session.borrow_mut() = session;
    }

    fn open_pending_context_menu(&self, event_loop: &ActiveEventLoop) {
        if self.pressed.get() != 0 {
            return;
        }
        let Some((entries, at)) = self.context.borrow_mut().take_if_idle(self.menu_open()) else {
            return;
        };
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let Ok(app_slot) = self.app.try_borrow() else {
            return;
        };
        let Some(app) = app_slot.as_deref() else {
            return;
        };
        let dpi = model::dpi_for_scale(self.scale.get());
        let palette =
            menu::MenuSession::menu_palette_for(self.appearance.get(), self.title_theme.get());
        let mut painter = runtime.painter();
        let session = menu::MenuSession::open_context(
            event_loop,
            &mut painter,
            &entries,
            app,
            at,
            self.work_area_px(),
            dpi,
            palette,
        );
        drop(app_slot);
        if session.is_some() {
            *self.menu_session.borrow_mut() = session;
        }
    }

    fn dispatch_menu_key(
        &self,
        event_loop: &ActiveEventLoop,
        physical: winit::keyboard::PhysicalKey,
        logical: &winit::keyboard::Key,
        mods: ModifiersState,
    ) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let response = {
            let Ok(app_slot) = self.app.try_borrow() else {
                return;
            };
            let Some(app) = app_slot.as_deref() else {
                return;
            };
            let mut session_slot = self.menu_session.borrow_mut();
            let Some(session) = session_slot.as_mut() else {
                return;
            };
            let mut painter = runtime.painter();
            session.on_key(event_loop, &mut painter, app, physical, logical, mods)
        };
        self.finish_menu_response(response);
    }

    fn scroll_open_menu(&self, delta: winit::event::MouseScrollDelta) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let Some(wid) = self.window_id.get() else {
            return;
        };
        let mut session_slot = self.menu_session.borrow_mut();
        if let Some(session) = session_slot.as_mut() {
            let mut painter = runtime.painter();
            session.on_wheel(&mut painter, wid, delta);
        }
    }

    fn handle_menu_window_event(
        self: &Rc<Self>,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        if !self
            .menu_session
            .borrow()
            .as_ref()
            .is_some_and(|s| s.owns_window(id))
        {
            return false;
        }
        let Some(runtime) = self.runtime.upgrade() else {
            return true;
        };
        let mut response = menu::MenuResponse::None;
        match event {
            WindowEvent::RedrawRequested => {
                if let Some(session) = self.menu_session.borrow_mut().as_mut() {
                    let mut painter = runtime.painter();
                    session.redraw(&mut painter, id);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Ok(app_slot) = self.app.try_borrow()
                    && let Some(app) = app_slot.as_deref()
                    && let Some(session) = self.menu_session.borrow_mut().as_mut()
                {
                    let mut painter = runtime.painter();
                    session.on_cursor_moved(
                        event_loop,
                        &mut painter,
                        app,
                        id,
                        position.x.round() as i32,
                        position.y.round() as i32,
                    );
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Ok(app_slot) = self.app.try_borrow()
                    && let Some(app) = app_slot.as_deref()
                    && let Some(session) = self.menu_session.borrow_mut().as_mut()
                {
                    let mut painter = runtime.painter();
                    response =
                        session.on_mouse_input(event_loop, &mut painter, app, id, *state, *button);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(session) = self.menu_session.borrow_mut().as_mut() {
                    let mut painter = runtime.painter();
                    session.on_wheel(&mut painter, id, *delta);
                }
            }
            WindowEvent::KeyboardInput {
                event: key_ev,
                is_synthetic: false,
                ..
            } if key_ev.state == winit::event::ElementState::Pressed => {
                if let Ok(app_slot) = self.app.try_borrow()
                    && let Some(app) = app_slot.as_deref()
                    && let Some(session) = self.menu_session.borrow_mut().as_mut()
                {
                    let mut painter = runtime.painter();
                    response = session.on_key(
                        event_loop,
                        &mut painter,
                        app,
                        key_ev.physical_key,
                        &key_ev.logical_key,
                        self.modifiers_state.get(),
                    );
                }
            }
            WindowEvent::CloseRequested => {
                response = menu::MenuResponse::Closed;
            }
            _ => {}
        }
        self.finish_menu_response(response);
        self.drain();
        true
    }

    fn finish_menu_response(&self, response: menu::MenuResponse) {
        match response {
            menu::MenuResponse::None => {}
            menu::MenuResponse::Closed => self.close_menu(),
            menu::MenuResponse::Run(action) => {
                self.close_menu();
                self.enqueue(Event::Named(action));
                self.request(FrameReason::Input);
            }
        }
    }

    fn run_menu_action(
        &self,
        app: &mut dyn AppHandler,
        window: &WindowHandle,
        action: menu::Action,
    ) {
        match action {
            menu::Action::Named(command) => {
                if app.command_visible(&command.name, &command.args)
                    && app.command_enabled(&command.name, &command.args)
                {
                    app.on_named_command(window, &command.name, &command.args);
                }
            }
            menu::Action::Minimize => window.minimize(),
            menu::Action::Zoom => window.zoom(),
            menu::Action::Quit => window.request_app_quit(),
            menu::Action::BringAll => {
                if let Some(runtime) = self.runtime.upgrade() {
                    let windows = runtime.windows.borrow().clone();
                    for host in windows
                        .iter()
                        .filter(|h| !h.closing.get() && h.id != self.id)
                    {
                        host.handle().focus();
                    }
                    window.focus();
                }
            }
        }
    }

    fn monitor_rects(&self, window: &Window) -> Vec<Rect> {
        let mut rects = Vec::new();
        if let Some(primary) = window.primary_monitor() {
            rects.push(monitor_rect(&primary));
        }
        for monitor in window.available_monitors() {
            let rect = monitor_rect(&monitor);
            if !rects.contains(&rect) {
                rects.push(rect);
            }
        }
        rects
    }

    fn sync_monitor_and_frame(&self, window: &Window) {
        if let Some(monitor) = window.current_monitor() {
            self.refresh.set(monitor_refresh_hz(&monitor));
        }
        if !self.fullscreen.get()
            && !window.is_maximized()
            && let Some(rect) = outer_rect_of(window)
        {
            self.normal_frame.set(Some(rect));
        }
    }

    fn with_app<T>(
        self: &Rc<Self>,
        call: impl FnOnce(&mut dyn AppHandler, &WindowHandle) -> T,
    ) -> Option<T> {
        let mut slot = self.app.try_borrow_mut().ok()?;
        let app = slot.as_deref_mut()?;
        let window = self.handle();
        let result = call(app, &window);
        app.update_text_input_focus(&window);
        self.sync_ime_suppression(app.suppress_native_composition());
        Some(result)
    }

    fn drain(self: &Rc<Self>) {
        if !self.ready.get() || self.app.try_borrow_mut().is_err() {
            return;
        }
        while !self.closing.get() {
            let Some(event) = self.events.borrow_mut().pop_front() else {
                break;
            };
            self.with_app(|app, w| match event {
                Event::Text(text) => app.on_text_input(w, text),
                Event::Command(command) => app.on_command(w, command),
                Event::Mouse(event, at) => {
                    let down = event.kind == MouseKind::Down;
                    if down {
                        self.context.borrow_mut().begin_click(at);
                    }
                    app.on_mouse(w, event);
                    if down {
                        self.context.borrow_mut().end_dispatch();
                    }
                }
                Event::Scroll(event) => app.on_scroll(w, event),
                Event::Named(action) => self.run_menu_action(app, w, action),
                Event::Resize => app.on_resize(w, self.size.get(), w.scale_factor()),
                Event::Moved => app.on_move(w),
                Event::Appearance => app.on_appearance(w, w.appearance()),
                Event::Preferences => {
                    app.on_accessibility_preferences(w, accessibility::Preferences::default())
                }
                Event::FocusLost => {
                    app.on_pointer_cancel(w);
                    app.on_text_input_focus_lost(w);
                }
                Event::Open(paths) => app.on_open_paths(w, &paths),
                Event::Close => {
                    if app.on_window_close_requested(w) {
                        w.close();
                    }
                }
            });
            self.flush_ime_discard();
            if self.runtime.upgrade().is_none_or(|r| r.stop.get()) {
                break;
            }
        }
        self.flush_ime_anchor();
    }

    fn render(self: &Rc<Self>, reason: FrameReason, received: Instant) -> Result<(), String> {
        self.with_app(|app, w| {
            app.on_frame(&mut FrameContext {
                window: w,
                received,
                reason,
            })
        })
        .unwrap_or(Ok(()))?;
        self.flush_ime_discard();
        if self.ime.borrow().active() {
            self.ime_anchor_dirty.set(true);
        }
        self.flush_ime_anchor();
        Ok(())
    }

    fn tick(self: &Rc<Self>, event_loop: &ActiveEventLoop, now: Instant) -> Result<(), String> {
        if !self.ready.get() || self.closing.get() {
            return Ok(());
        }
        self.drain();
        if self.closing.get() || self.runtime.upgrade().is_none_or(|r| r.stop.get()) {
            return Ok(());
        }
        self.open_pending_context_menu(event_loop);
        if !self.is_drawable() {
            if self.idle_at.get() <= now {
                self.idle_at.set(now + IDLE_PERIOD);
                self.with_app(|app, w| app.on_idle(w));
            }
            return Ok(());
        }
        let period = Duration::from_secs_f64(1. / f64::from(self.refresh.get().max(10)));
        if let Some(reason) = self.frames.borrow_mut().take(now, period) {
            let reason = if self.first_present.replace(false) {
                FrameReason::StartupPresent
            } else {
                reason
            };
            self.render(reason, now)?;
        }
        Ok(())
    }

    fn run_idle_prompt(self: &Rc<Self>) {
        if self.idle_prompt.replace(false) && !self.closing.get() {
            self.with_app(|app, w| app.on_idle_prompt(w));
        }
    }

    fn wake(&self, now: Instant) -> Option<Instant> {
        if !self.events.borrow().is_empty()
            || (!self.menu_open() && self.pressed.get() == 0 && self.context.borrow().is_pending())
        {
            Some(now)
        } else if !self.is_drawable() {
            Some(self.idle_at.get())
        } else {
            self.frames.borrow().wake(now)
        }
    }

    /// Drops the native `winit::window::Window`. Callers MUST drop or retire any
    /// `Renderer` / `wgpu::Surface` owned by `self.app` BEFORE invoking this method.
    fn destroy_native_window(&self) {
        self.ready.set(false);
        self.closing.set(true);
        self.visible.set(false);
        self.focused.set(false);
        self.close_menu();
        self.window_id.set(None);
        drop(self.window.borrow_mut().take());
    }
}

struct Runtime {
    epoch: Instant,
    display: RefCell<Option<OwnedDisplayHandle>>,
    active_loop: Cell<Option<NonNull<ActiveEventLoop>>>,
    painter: RefCell<Option<menu::MenuPainter>>,
    windows: RefCell<Vec<Rc<Host>>>,
    template: RefCell<Option<Rc<Host>>>,
    factory: RefCell<Option<Factory>>,
    next_id: Cell<u64>,
    stop: Cell<bool>,
    quit_requested: Cell<bool>,
    failure: RefCell<Option<String>>,
    external_open: RefCell<Vec<PathBuf>>,
    reopen_not_before: Cell<Instant>,
    memory_pressure: Option<memory_guard::linux::PressureSource>,
}

/// Scoped RAII guard exposing `&ActiveEventLoop` to synchronous `WindowHandle::new_window`
/// calls made from `AppHandler` callbacks on the single UI thread.
struct LoopScope<'a> {
    runtime: &'a Runtime,
    previous: Option<NonNull<ActiveEventLoop>>,
}

impl<'a> LoopScope<'a> {
    fn enter(runtime: &'a Runtime, event_loop: &'a ActiveEventLoop) -> Self {
        let previous = runtime.active_loop.replace(Some(NonNull::from(event_loop)));
        Self { runtime, previous }
    }
}

impl Drop for LoopScope<'_> {
    fn drop(&mut self) {
        self.runtime.active_loop.set(self.previous);
    }
}

impl Runtime {
    fn painter(&self) -> std::cell::RefMut<'_, menu::MenuPainter> {
        let mut borrow = self.painter.borrow_mut();
        if borrow.is_none() {
            *borrow = Some(menu::MenuPainter::new());
        }
        std::cell::RefMut::map(borrow, |opt| opt.as_mut().expect("painter initialized"))
    }

    fn lookup(&self, id: WindowId) -> Option<Rc<Host>> {
        self.windows
            .borrow()
            .iter()
            .find(|host| host.window_id.get() == Some(id))
            .cloned()
    }

    fn launch(
        self: &Rc<Self>,
        options: WindowOptions,
        app: Box<dyn AppHandler>,
    ) -> Result<WindowHandle, String> {
        let ptr = self
            .active_loop
            .get()
            .ok_or("native event loop is not inside an active callback")?;
        // SAFETY: `LoopScope` guarantees `ptr` is a live shared `&ActiveEventLoop` on this
        // single-threaded UI stack frame, and `ActiveEventLoop` has no `&mut` APIs.
        let event_loop = unsafe { ptr.as_ref() };
        self.launch_with_loop(event_loop, options, app)
    }

    fn launch_with_loop(
        self: &Rc<Self>,
        event_loop: &ActiveEventLoop,
        options: WindowOptions,
        app: Box<dyn AppHandler>,
    ) -> Result<WindowHandle, String> {
        if self.stop.get() {
            return Err("native event loop has stopped".into());
        }
        if ![options.size.width, options.size.height]
            .into_iter()
            .all(|n| n.is_finite() && n > 0.)
        {
            return Err("invalid window size".into());
        }

        let activate = app.activate_on_open();
        let mut attrs = Window::default_attributes()
            .with_title(options.title.clone())
            .with_inner_size(LogicalSize::new(options.size.width, options.size.height))
            .with_decorations(true)
            .with_visible(false);
        attrs = WindowAttributesExtWayland::with_name(attrs, "velocity", "velocity");
        attrs = WindowAttributesExtX11::with_name(attrs, "velocity", "velocity");
        if let Some(min) = options.min_size.filter(|s| s.width > 0. && s.height > 0.) {
            attrs = attrs.with_min_inner_size(LogicalSize::new(min.width, min.height));
        }
        if let Some(pos) = options.position {
            attrs = attrs.with_position(PhysicalPosition::new(
                pos.x.round() as i32,
                pos.y.round() as i32,
            ));
        }
        if options.kind == WindowKind::Utility && !event_loop.is_wayland() {
            attrs = attrs.with_x11_window_type(vec![WindowType::Utility]);
        }

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| format!("create_window: {e}"))?,
        );
        window.set_ime_allowed(true);

        let scale = model::normalized_scale(window.scale_factor());
        let inner = window.inner_size();
        let size = if inner.width > 0 && inner.height > 0 {
            model::logical_size(inner.width, inner.height, scale)
        } else {
            options.size
        };
        let refresh = window
            .current_monitor()
            .or_else(|| window.primary_monitor())
            .map_or(60, |m| monitor_refresh_hz(&m));
        let appearance = match window.theme() {
            Some(Theme::Light) => Appearance::Light,
            Some(Theme::Dark) => Appearance::Dark,
            None => shell::default_appearance(),
        };

        let host = Host::new(
            self,
            Arc::clone(&window),
            size,
            scale,
            refresh,
            appearance,
            options.title,
            app,
        );
        if let Some(min) = options.min_size {
            host.minimum_size.set(min);
        }
        self.windows.borrow_mut().push(Rc::clone(&host));

        let startup = (|| {
            host.with_app(|app, w| {
                app.on_platform_phase("native_window_created");
                app.on_start(w)
            })
            .expect("new host owns an app")?;
            host.with_app(|app, _| app.on_platform_phase("native_start_ready"));
            host.ready.set(true);
            if !host.closing.get() && !self.stop.get() {
                host.with_app(|app, _| app.on_platform_phase("native_menu_ready"));
                host.enqueue(Event::Preferences);
                host.drain();
                host.with_app(|app, _| app.on_platform_phase("native_preferences_ready"));
                host.render(FrameReason::StartupPrepare, Instant::now())?;
                host.with_app(|app, _| app.on_platform_phase("first_frame_prepared_before_show"));
            }
            Ok::<_, String>(())
        })();

        if let Err(error) = startup {
            self.windows.borrow_mut().retain(|w| w.id != host.id);
            // Drop `app` (and its `Renderer` / `wgpu::Surface`) before destroying `Window`.
            drop(host.app.borrow_mut().take());
            host.destroy_native_window();
            return Err(error);
        }

        if !host.closing.get() && !self.stop.get() {
            window.set_visible(true);
            if activate {
                window.focus_window();
                host.focused.set(true);
                PROMPT_FOREGROUND_SINCE.set(Some(Instant::now()));
                memory_guard::became_foreground();
            }
            host.with_app(|app, _| app.on_platform_phase("window_shown"));
            host.visible.set(true);
            host.request(FrameReason::Resize);
            window.request_redraw();
            if let Some(old) = self.template.borrow_mut().take() {
                self.release_host(old);
            }
        }
        Ok(host.handle())
    }

    fn release_host(&self, host: Rc<Host>) {
        let Ok(mut slot) = host.app.try_borrow_mut() else {
            self.windows.borrow_mut().push(host);
            return;
        };
        // Drop `app` (and any `Renderer` / `wgpu::Surface`) strictly before `Window`.
        let app = slot.take();
        drop(slot);
        drop(app);
        host.destroy_native_window();
    }

    fn reap(&self) {
        let closing: Vec<_> = {
            let mut windows = self.windows.borrow_mut();
            let (keep, close) = std::mem::take(&mut *windows)
                .into_iter()
                .partition(|h| !h.closing.get());
            *windows = keep;
            close
        };
        if closing.is_empty() {
            return;
        }
        let mut retain_template = self.windows.borrow().is_empty() && !self.stop.get();
        for host in closing.into_iter().rev() {
            if retain_template {
                retain_template = false;
                // Release GPU surface/font resources first, then destroy the native
                // window and retain the handler as a windowless IPC/reopen template.
                host.with_app(|app, _| app.on_retire_window());
                host.events.borrow_mut().clear();
                host.context.borrow_mut().cancel();
                host.destroy_native_window();
                host.idle_at.set(Instant::now());
                if let Some(old) = self.template.replace(Some(host)) {
                    self.release_host(old);
                }
                memory_guard::linux::request_window_close_release();
            } else {
                self.release_host(host);
                memory_guard::linux::request_window_close_release();
            }
        }
    }

    fn approve_quit(&self) {
        if !self.quit_requested.replace(false) {
            return;
        }
        let mut windows = self.windows.borrow().clone();
        windows.sort_by_key(|w| !w.handle().is_focused());
        if windows.iter().filter(|w| !w.closing.get()).all(|w| {
            w.with_app(|app, window| app.on_quit_requested(window))
                .unwrap_or(false)
        }) {
            let approved = if let Some(window) = windows.iter().find(|w| !w.closing.get()) {
                window.with_app(|app, w| app.on_quit_approved(w))
            } else {
                self.template
                    .borrow()
                    .as_ref()
                    .and_then(|window| window.with_app(|app, w| app.on_quit_approved(w)))
            };
            self.stop.set(approved.unwrap_or(true));
        }
    }

    fn route_external_opens(self: &Rc<Self>, now: Instant) {
        if self.external_open.borrow().is_empty() {
            return;
        }
        let windows = self.windows.borrow().clone();
        let routes: Vec<_> = windows
            .iter()
            .filter(|h| !h.closing.get())
            .map(|host| OpenHost {
                id: host.id,
                ready: host.ready.get(),
                key: host.handle().is_focused(),
            })
            .collect();
        if let Some(id) = open_target(&routes)
            && let Some(host) = windows.iter().find(|host| host.id == id)
        {
            host.enqueue(Event::Open(self.external_open.take()));
        } else if routes.is_empty() && now >= self.reopen_not_before.get() {
            self.reopen_not_before.set(now + IDLE_PERIOD);
            let template = self.template.borrow().clone();
            if let Some(template) = template {
                template.with_app(|app, w| app.on_reopen(w));
            }
            if !self.windows.borrow().iter().any(|h| !h.closing.get()) {
                let factory = self.factory.borrow_mut().take();
                if let Some(mut factory) = factory {
                    let created = factory().and_then(|(options, app)| self.launch(options, app));
                    if let Err(error) = created {
                        eprintln!("velocity: could not reopen a window: {error}");
                    }
                    let mut slot = self.factory.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(factory);
                    }
                }
            }
            if !self.windows.borrow().iter().any(|h| !h.closing.get()) {
                self.external_open.borrow_mut().clear();
            }
        }
    }

    fn poll_memory(&self, now: Instant, windows: &[Rc<Host>]) {
        let quiet = LAST_PROMPT_INPUT.get().is_none_or(|at| {
            now.saturating_duration_since(at) >= memory_guard::linux::CLOSE_RELEASE_QUIET
        });
        let _ = memory_guard::linux::flush_close_release(now, quiet);
        let ready = |host: &Host| host.ready.get() && !host.closing.get();
        memory_guard::service(
            now,
            || windows.iter().any(|host| ready(host)),
            || {
                let drawable = windows.iter().any(|host| ready(host) && host.is_drawable());
                let foreground = drawable && windows.iter().any(|host| host.focused.get());
                let dragging = foreground && windows.iter().any(|host| host.pressed.get() != 0);
                (foreground, dragging)
            },
            || self.memory_pressure.as_ref()?.poll(now),
            || {
                memory_guard::sum_documents(windows.iter().filter_map(|host| {
                    if !ready(host) {
                        return None;
                    }
                    host.app.borrow().as_ref()?.memory_guard_document_bytes()
                }))
            },
            |request| {
                memory_guard::sum_caches(windows.iter().filter_map(|host| {
                    if !ready(host) {
                        return None;
                    }
                    request.deliver(host.app.borrow_mut().as_deref_mut()?)
                }))
            },
        );
    }

    fn memory_wake(&self, now: Instant) -> Option<Instant> {
        let quiet_at = LAST_PROMPT_INPUT
            .get()
            .map(|at| at + memory_guard::linux::CLOSE_RELEASE_QUIET);
        let close = memory_guard::linux::close_release_due().map(|due| match quiet_at {
            Some(quiet_at) => due.max(quiet_at),
            None => due,
        });
        close.into_iter().chain(memory_guard::next_wake(now)).min()
    }
}

struct SessionGuard(Rc<Runtime>);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let runtime = &self.0;
        runtime.stop.set(true);
        let mut windows = runtime.windows.take();
        windows.extend(runtime.template.take());
        // Drop every AppHandler (and its `Renderer` / `wgpu::Surface`) before
        // releasing any native `Window` or the display connection.
        for host in &windows {
            drop(host.app.borrow_mut().take());
        }
        for host in windows {
            host.destroy_native_window();
        }
        drop(runtime.painter.borrow_mut().take());
        drop(runtime.display.borrow_mut().take());
        shell::drop_clipboard();
    }
}

struct Runner {
    runtime: Rc<Runtime>,
    initial: Option<(WindowOptions, Box<dyn AppHandler>)>,
}

impl ApplicationHandler for Runner {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: StartCause) {
        if self.runtime.stop.get() {
            event_loop.exit();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let _scope = LoopScope::enter(&self.runtime, event_loop);
        if self.runtime.display.borrow().is_none() {
            *self.runtime.display.borrow_mut() = Some(event_loop.owned_display_handle());
        }
        if let Some((options, app)) = self.initial.take()
            && let Err(error) = self.runtime.launch_with_loop(event_loop, options, app)
        {
            self.runtime.failure.replace(Some(error));
            self.runtime.stop.set(true);
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.runtime.stop.get() {
            event_loop.exit();
            return;
        }
        let _scope = LoopScope::enter(&self.runtime, event_loop);

        // Route events owned by an active self-drawn menu bar or popup panel first.
        let hosts = self.runtime.windows.borrow().clone();
        for host in &hosts {
            if host.handle_menu_window_event(event_loop, window_id, &event) {
                return;
            }
        }

        let Some(host) = self.runtime.lookup(window_id) else {
            return;
        };

        match event {
            WindowEvent::CloseRequested => {
                host.close_menu();
                host.enqueue(Event::Close);
                host.drain();
            }
            WindowEvent::Destroyed => {
                host.close_menu();
                if !host.closing.replace(true) && host.ready.get() && !self.runtime.stop.get() {
                    host.window_id.set(None);
                }
            }
            WindowEvent::Resized(physical) => {
                host.close_menu();
                let window_opt = host.window.borrow().clone();
                let is_min = window_opt
                    .as_ref()
                    .and_then(|w| w.is_minimized())
                    .unwrap_or(false)
                    || (physical.width == 0 && physical.height == 0);
                host.minimized.set(is_min);
                if let Some(w) = &window_opt {
                    host.fullscreen.set(w.fullscreen().is_some());
                    host.sync_monitor_and_frame(w);
                }
                if !is_min && physical.width > 0 && physical.height > 0 {
                    let size =
                        model::logical_size(physical.width, physical.height, host.scale.get());
                    if host.size.replace(size) != size {
                        host.enqueue(Event::Resize);
                    }
                    host.request(FrameReason::Resize);
                    host.ime_anchor_dirty.set(true);
                    host.drain();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                host.close_menu();
                let scale = model::normalized_scale(scale_factor);
                let changed = (host.scale.replace(scale) - scale).abs() > f64::EPSILON;
                if let Some(w) = host.window.borrow().as_ref() {
                    let inner = w.inner_size();
                    if inner.width > 0 && inner.height > 0 {
                        host.size
                            .set(model::logical_size(inner.width, inner.height, scale));
                    }
                    host.sync_monitor_and_frame(w);
                }
                if changed {
                    host.enqueue(Event::Resize);
                    host.request(FrameReason::Resize);
                    host.ime_anchor_dirty.set(true);
                    host.drain();
                }
            }
            WindowEvent::Moved(_) => {
                host.close_menu();
                if let Some(w) = host.window.borrow().as_ref() {
                    host.sync_monitor_and_frame(w);
                }
                host.enqueue(Event::Moved);
                host.drain();
            }
            WindowEvent::Focused(focused) => {
                host.focused.set(focused);
                if focused {
                    if host.is_drawable() {
                        PROMPT_FOREGROUND_SINCE.set(Some(Instant::now()));
                        memory_guard::became_foreground();
                    }
                    host.request(FrameReason::Resize);
                } else {
                    host.close_menu();
                    host.bare_alt.set(false);
                    host.sides.set(model::ModifierSides::default());
                    host.modifiers_state.set(ModifiersState::empty());
                    host.pressed.set(0);
                    if let Some(discard) = host.ime.borrow_mut().reset() {
                        host.enqueue(Event::Text(discard));
                    }
                    host.context.borrow_mut().cancel();
                    host.enqueue(Event::FocusLost);
                    host.request(FrameReason::Resize);
                    host.drain();
                }
            }
            WindowEvent::Occluded(occluded) => {
                host.occluded.set(occluded);
                if !occluded {
                    host.request(FrameReason::Resize);
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                host.close_menu();
                let next = match theme {
                    Theme::Dark => Appearance::Dark,
                    Theme::Light => Appearance::Light,
                };
                if host.appearance.replace(next) != next {
                    host.enqueue(Event::Appearance);
                    host.request(FrameReason::Resize);
                    host.drain();
                }
            }
            WindowEvent::DroppedFile(path) => {
                host.enqueue(Event::Open(vec![path]));
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let state = modifiers.state();
                host.modifiers_state.set(state);
                let mut sides = host.sides.get();
                sides.reconcile(state);
                host.sides.set(sides);
                if state.control_key() || state.shift_key() || state.super_key() {
                    host.bare_alt.set(false);
                }
            }
            WindowEvent::KeyboardInput {
                event: key_event,
                is_synthetic,
                ..
            } => {
                host.handle_keyboard_input(event_loop, &key_event, is_synthetic);
            }
            WindowEvent::Ime(ime_event) => {
                host.handle_ime_event(ime_event);
            }
            WindowEvent::CursorMoved { position, .. } => {
                host.handle_cursor_moved(position);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                host.handle_mouse_input(state, button);
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                host.handle_mouse_wheel(delta, phase);
            }
            WindowEvent::RedrawRequested => {
                host.request(FrameReason::Resize);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let _scope = LoopScope::enter(&self.runtime, event_loop);
        if !self.runtime.stop.get() {
            self.runtime.approve_quit();
        }
        if self.runtime.stop.get() {
            event_loop.exit();
            return;
        }
        self.runtime.reap();
        let now = Instant::now();
        self.runtime.route_external_opens(now);
        self.runtime.reap();

        let windows = self.runtime.windows.borrow().clone();
        for host in &windows {
            if let Err(error) = host.tick(event_loop, Instant::now()) {
                self.runtime.failure.replace(Some(error));
                self.runtime.stop.set(true);
                event_loop.exit();
                return;
            }
            if self.runtime.stop.get() || self.runtime.quit_requested.get() {
                break;
            }
            host.run_idle_prompt();
        }

        if self.runtime.stop.get() {
            event_loop.exit();
            return;
        }
        if self.runtime.quit_requested.get() || windows.iter().any(|w| w.closing.get()) {
            event_loop.set_control_flow(ControlFlow::Poll);
            return;
        }

        self.runtime.poll_memory(Instant::now(), &windows);

        let template = self.runtime.template.borrow().clone();
        if windows.is_empty() {
            if let Some(template) = &template {
                let now = Instant::now();
                if template.idle_at.get() <= now {
                    template.idle_at.set(now + IDLE_PERIOD);
                    template.with_app(|app, w| app.on_idle(w));
                    if self.runtime.stop.get() {
                        event_loop.exit();
                        return;
                    }
                    if !self.runtime.windows.borrow().is_empty()
                        || self.runtime.quit_requested.get()
                    {
                        event_loop.set_control_flow(ControlFlow::Poll);
                        return;
                    }
                }
            } else if self.runtime.factory.borrow().is_none() {
                self.runtime.stop.set(true);
                event_loop.exit();
                return;
            }
        }

        let now = Instant::now();
        let deadline = windows
            .iter()
            .filter_map(|w| w.wake(now))
            .chain(if windows.is_empty() {
                template.as_ref().map(|w| w.idle_at.get())
            } else {
                None
            })
            .chain(
                (!self.runtime.external_open.borrow().is_empty())
                    .then_some(self.runtime.reopen_not_before.get()),
            )
            .chain(self.runtime.memory_wake(now))
            .min();

        match deadline {
            None => event_loop.set_control_flow(ControlFlow::Wait),
            Some(at) if at <= now => event_loop.set_control_flow(ControlFlow::Poll),
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
        }
    }
}

fn outer_rect_of(window: &Window) -> Option<Rect> {
    let pos = window.outer_position().ok()?;
    let size = window.outer_size();
    (size.width > 0 && size.height > 0).then(|| Rect {
        x: f64::from(pos.x),
        y: f64::from(pos.y),
        width: f64::from(size.width),
        height: f64::from(size.height),
    })
}

fn monitor_rect(monitor: &MonitorHandle) -> Rect {
    let pos = monitor.position();
    let size = monitor.size();
    Rect {
        x: f64::from(pos.x),
        y: f64::from(pos.y),
        width: f64::from(size.width),
        height: f64::from(size.height),
    }
}

fn monitor_refresh_hz(monitor: &MonitorHandle) -> u32 {
    monitor
        .refresh_rate_millihertz()
        .map(|mhz| ((mhz + 500) / 1000).clamp(10, 1000))
        .unwrap_or(60)
}

pub(super) fn accent_color() -> Option<[f32; 4]> {
    shell::accent_color()
}

pub(super) fn system_dark_appearance() -> Option<bool> {
    shell::system_dark_appearance()
}

pub(super) fn run(options: WindowOptions, app: Box<dyn AppHandler>) -> Result<(), String> {
    let event_loop = EventLoop::new()
        .map_err(|e| format!("Linux display connection failed (Wayland/X11): {e}"))?;
    memory_guard::reset();
    let now = Instant::now();
    let session = SessionGuard(Rc::new(Runtime {
        epoch: now,
        display: RefCell::new(None),
        active_loop: Cell::new(None),
        painter: RefCell::new(None),
        windows: RefCell::new(Vec::new()),
        template: RefCell::new(None),
        factory: RefCell::new(None),
        next_id: Cell::new(1),
        stop: Cell::new(false),
        quit_requested: Cell::new(false),
        failure: RefCell::new(None),
        external_open: RefCell::new(Vec::new()),
        reopen_not_before: Cell::new(now),
        memory_pressure: memory_guard::linux::PressureSource::new(),
    }));
    let mut runner = Runner {
        runtime: Rc::clone(&session.0),
        initial: Some((options, app)),
    };
    event_loop
        .run_app(&mut runner)
        .map_err(|e| format!("Linux event loop failed: {e}"))?;
    session.0.failure.borrow_mut().take().map_or(Ok(()), Err)
}
