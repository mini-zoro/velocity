# vel-platform

Native macOS (AppKit), Windows (Win32), and Linux (Wayland/X11 via `winit` 0.30)
platform layer for Velocity (Apache-2.0). Other targets expose the coordinate/input
API and an unsupported-platform stub. No renderer dependency or vel-buffer dependency.

`Platform::run(app)` / `run_with_options` own NSApplication, a retained delegate,
NSWindow, a layer-hosting NSView, and an observed CAMetalLayer. WindowHandle clones
retain the owner and are main-thread-only. The renderer must retain a handle until
its unsafe CoreAnimationLayer surface is destroyed. App callbacks are serialized;
reentrant native notifications are queued rather than borrowing the app twice.
The renderer/surface is dropped before detaching the view on shutdown.

The regular activation policy supports terminal launches without a bundle. A minimal
App/Edit menu routes About/Hide/Quit to AppKit and editing actions through the first
responder. Window tabbing is disabled; fullscreen is native. Backing/size/screen
changes update frame, contentsScale and drawableSize with implicit animations disabled.
Live resize draws synchronously. Effective appearance changes reach the app. Text
uses an I-beam cursor; pasteboard read/write uses NSPasteboardTypeString.

## Startup and pacing

Both startup frame callbacks run inside applicationDidFinishLaunching:

1. Construct hidden window/layer; initialize fonts, surface and pipeline in on_start.
2. StartupPrepare builds/uploads/submits the complete text frame to an offscreen texture.
3. orderFront, then StartupPresent immediately acquires/copies/presents it in the same callback.
4. Start dirty-only, view-bound CADisplayLink pacing. Pause the link while idle or occluded.

Reentrant resize/updateLayer notifications cannot draw before the explicit startup
present call. If orderFront constrains the size or changes scale, the app rebuilds
the prepared texture immediately before that presentation and logs the extra phase.
Hidden layers need not provide a drawable. No display-link tick or redraw-event round
trip gates the first presentation. Surface acquisition failure uses a one-shot retry,
recorded separately. Native key/text input also flushes a dirty frame immediately;
scroll/animation can request the screen's maximum refresh rate. Timers use common
run-loop modes and do not keep an idle display link running.

ObservedLayer overrides nextDrawable only to attach MTLDrawable.addPresentedHandler.
It calls the superclass and returns the same drawable to wgpu. No private wgpu fields,
swizzling, or alternate drawable acquisition are used. Handler state is Arc/Mutex +
atomic sequence; callbacks never touch AppKit or the editor. Positive presentedTime
is translated from CACurrentMediaTime to Instant; callback receipt is separate. The
queue is bounded. nextDrawable timeout is enabled, and automatic modes have an
independent watchdog even if a driver call blocks.

## NSTextInputClient

All required methods are implemented: insertText with replacementRange, setMarkedText
with relative selectedRange and document replacementRange, unmarkText, hasMarkedText,
markedRange, selectedRange, attributedSubstring/actualRange, validAttributes,
firstRect/actualRange, characterIndexForPoint, and doCommandBySelector. NSString and
NSAttributedString are accepted. NSNotFound stays None. UTF-16 conversions use vel-text;
split-surrogate nonempty ranges expand to scalar boundaries. Queries include inline
marked text. The app implements snapshot, range geometry and hit-testing callbacks.

Each keyDown goes through interpretKeyEvents first. Physical key observers then receive
code, both character strings, raw modifier bits including device-dependent left/right,
repeat, and native/monotonic timestamps. KeyUp and flagsChanged are also delivered.
Standard selectors map deletion, newlines, tabs, selection movement, word/document
movement and clipboard/history actions to neutral commands.

View geometry uses top-left logical points. AppKit convertRect:toView: plus
convertRectToScreen: handle the flipped view, Retina, window origin and multiple
screens. The reverse path handles characterIndexForPoint. No manual Retina multiplier
is used for candidate windows. Offscreen anchors are clamped to the content area.

Kernel process birth, RSS and TASK_VM_INFO REV1 physical footprint need no window
server. Their ABIs and error/short-reply checks are tested headlessly, along with
UTF-16 range handling. Native delivery, press-and-hold, reconversion, resize and
multi-display behavior need verification on a real Mac.


WindowHandle exposes current keyboard focus, effective appearance and the last acquired
drawable sequence. The editor uses these to paint inactive selections, select the initial
scheme before first presentation, and correlate exact highlighted frames with native scanout.
All three have deterministic unsupported-platform stubs.


Round 7 adds `WindowHandle::new_window` on the current AppKit loop, `request_close`/`close`,
`toggle_full_screen` and a separate `AppHandler::on_window_close_requested` hook. Windows own
independent hosts/layers/renderers. Application quit validates every live window before stopping
the loop; a window close releases its editor/worker state while siblings remain alive. Round 14
retains the final closed handler as a reopen/IPC template, as described below. Native
window tabs remain disabled. Unit tests still construct no AppKit or Metal objects; the
multi-window/full-screen bridge is compiled here and requires the velocity human checklist.


Round 10 adds `WindowHandle::set_title_bar_theme`: appearance is applied to the native title-bar
view, preserving OS appearance notifications for the document. None restores system appearance;
a supplied background uses straight-alpha sRGB. This compiles headlessly; visual title-bar and
multi-display behavior require the native reviewer checklist.

## Finder, Dock, and closed-window lifecycle

`application:openURLs:` and `application:openFiles:` enqueue path batches until a host has
completed `on_start` and startup presentation. All currently queued batches are drained into
one ordered path list before `on_open_paths` runs, so a one-shot LaunchServices proxy can
forward the complete payload and quit after acknowledgement. Requests route to the current key host,
falling back to a live host when all windows are minimized. The content view accepts file
URLs across editor, tabs, and side bar; opening a drop never moves the source. Text drops
are not interpreted as paths. URL-to-path conversion preserves filesystem bytes.

New `AppHandler` callbacks (all default to no-ops):

```rust,ignore
fn on_open_paths(&mut self, window: &WindowHandle, paths: &[std::path::PathBuf]);
fn on_reopen(&mut self, window: &WindowHandle);
fn on_idle(&mut self, window: &WindowHandle);
fn command_visible(&self, name: &str, args: &str) -> bool; // default true
fn command_checked(&self, name: &str, args: &str) -> bool; // default false
```

Closing the last window leaves the process running and retains its handler/handle as a
template. Ordinary input, drawing, and display-link ticks stop for that host. A Dock reopen
or an external open first calls `on_reopen` on the template, which should construct a fresh
window using `window.new_window(...)`; queued paths then reach that new host's
`on_open_paths`. The app owns path validation, file/folder/binary/large-file routing, tab
deduplication, and error presentation. The launcher must preserve LaunchServices events by
running its GUI in-process when launched by LaunchServices.

While no live windows exist, a 100 ms main-thread timer calls `on_idle` without calling
`on_frame` or acquiring drawables. Use this to poll IPC and force incoming requests into new
windows. The timer stops when a live window launches. Explicit `quit` still stops the loop.

Alternatively, register a process-wide factory with
`WindowHandle::set_window_factory(factory)`, where `factory` is
`impl FnMut() -> Result<(WindowOptions, Box<dyn AppHandler>), String> + 'static`.
It is independent of closed handler state and runs if `on_reopen` did not create a window.
No factory or app-state borrow crosses factory invocation. Failed creation retains queued
opens and waits for another request instead of retrying on every idle tick.

## Deferred native context menus and file services

`WindowHandle::show_context_menu(&[MenuEntry]) -> bool` queues a native popup; the return
value indicates acceptance, not a selected command. The platform captures native mouse-down
events, including primary presses for Git status menus. An origin survives `on_mouse`, so
`on_frame` may offer a menu after a spelling worker completes. A later mouse press replaces
the origin and cancels any queued old popup; displaying a popup consumes the origin. Apps
must cancel stale pending worker menus on a subsequent click as well.

`WindowHandle::cancel_context_menu(&self)` clears the retained click origin and any queued
popup when tracking has not started. Call it alongside clearing App's pending menu on key
down, text input, standard selector commands, and scrolling. A selector that was already
scheduled then has no popup to display. Cancellation only changes Rust state and does not
enter AppKit or dismiss an actively tracking menu; the unsupported-platform stub is a no-op.

`MouseEvent::is_context_click()` recognizes secondary/trackpad and Control-primary presses.
Check it before primary caret/selection handling. The app supplies all context in the
existing opaque `MenuEntry::args` JSON string. No `MenuEntry` fields have changed.

Tracking runs on a later default-mode main-run-loop turn, after every host borrow ends.
Enabled, visible, and checked flags are snapshotted using `command_enabled`,
`command_visible`, and `command_checked` with those exact args. Hidden entries and empty
submenus are removed, and separators normalized. Each native target owns its command/args
independently of menu-bar tags. A selection is delivered through `on_named_command` after
native tracking returns. Context popups never call `set_menu`; its owner/content cache and
display-link scroll/mouse-move coalescing are preserved. Menu-bar flags update before a
menu opens, without defeating installation deduplication.

`WindowHandle::trash_file(&Path) -> Result<(), String>` calls
`NSFileManager::trashItemAtURL` with no unlink fallback. Confirmation belongs to the app.
`WindowHandle::reveal_file(&Path) -> Result<(), String>` selects the item in Finder.
`NativeFileOperations` exposes `trash_file`, `reveal_file`, and `copy_text` for injection in
headless file-command tests. Unsupported-platform methods report errors and never delete
items. Existing clipboard methods remain available. `set_title(&str)` now compares its
cached title before allocating native strings or messaging AppKit.

Focused verification: `cargo test --locked -p vel-platform --lib`,
`cargo clippy --locked -p vel-platform --all-targets -- -D warnings`, and
`RUSTDOCFLAGS='-D warnings' cargo doc --locked -p vel-platform --no-deps`.
Native behavior and performance need verification on a real Mac; unit tests create no
native windows, menus, or Metal resources.

## Linux backend (Wayland and X11)

The Linux backend (`src/linux.rs` and `src/linux/*.rs`) targets `x86_64` and `aarch64`
desktops over both Wayland and X11 through `winit` 0.30 (`wayland`, `wayland-dlopen`,
`x11`, `rwh_06`) and aligns its window lifecycle, input, and menu semantics with the
Windows backend:

- **Startup, pacing, and multi-window lifecycle**: Windows are created hidden, run
  `on_start` and `FrameReason::StartupPrepare` offscreen, then map/show and present
  `StartupPresent`. Refresh-paced `request_frame`, `request_frame_at`, and
  `set_animating` coalesce deadlines via `ControlFlow::WaitUntil` at the monitor's
  reported refresh rate (60 Hz fallback). Closing the last window calls
  `AppHandler::on_retire_window` to drop its `wgpu::Surface` before destroying the
  native window, then retains the handler as a windowless template polling `on_idle`
  every 100 ms for IPC/reopen requests (`new_window` / `set_window_factory`).
- **Surface ownership**: `WindowHandle` exposes a cycle-free `SurfaceWindow`
  implementing `raw-window-handle` 0.6 (`HasWindowHandle` + `HasDisplayHandle`) and an
  event-loop `DisplayConnection` (`OwnedDisplayHandle`). `vel-render` enables `wgpu`
  30.0.2 `vulkan` + `gles` backends (allowing Mesa `lavapipe` software rendering) and
  drops `wgpu::Surface` strictly before `SurfaceWindow`.
- **Keyboard and IME**: Physical Left/Right `Ctrl` maps to logical Command (`1 << 20`)
  so `Ctrl+Click` adds carets rather than triggering a secondary click, `AltGr` routes
  to printable text, and physical `Super` maps to keyboard bit `1 << 18`. `winit`
  `WindowEvent::Ime` (`Enabled`, UTF-8 byte-indexed `Preedit`, `Commit`, `Disabled`)
  converts preedit selections to UTF-16 `Utf16Range`, maps empty `Preedit` to
  `TextInput::Discard` ahead of `Commit`, and updates candidate geometry via
  `Window::set_ime_cursor_area`.
- **Self-drawn menus**: Reuses `menu_view` and `menu_skin` to render a theme-matched
  menu bar (toggled with bare `Alt`, `F10`, or `Alt+<mnemonic>`) and cascading
  dropdown/context popups (`show_context_menu` / `cancel_context_menu`) using `swash`
  onto borderless `softbuffer` popup windows.
- **Fonts, shell, and metrics**: `src/fonts/linux.rs` discovers system and fontconfig
  faces via `fontdb` + `swash` (with locale-ordered CJK and color-emoji fallback,
  mapping only read-only system font roots and copying replaceable user font files).
  Clipboard plain text and HTML (`RichClipboard`) use `arboard` with a persistent UI
  thread connection; file/folder/save/alert dialogs use `rfd` (`gtk3` / portal);
  `trash_file` implements the FreeDesktop.org Trash 1.0 specification without an
  `unlink` fallback; `reveal_file` / `show_directory` / `open_local_html` use D-Bus
  `org.freedesktop.FileManager1` with `xdg-open` fallback; process birth, RSS, CPU
  times, memory footprint, and system memory pressure read `/proc` and `getrusage`.

### Known Linux desktop limitations

- **Wayland window decorations (CSD vs SSD)**: Server-side decorations (`xdg-decoration`)
  are requested and work natively on X11, KDE Plasma (KWin), Sway, and wlroots
  compositors. Wayland compositors that refuse SSD (notably GNOME Mutter) display the
  window without a client-side title bar because `wayland-csd-adwaita` is intentionally
  omitted to avoid pulling in a heavyweight CSD toolkit.
- **Wayland global coordinates and floating drag images**: Core Wayland (`xdg-shell`)
  does not expose global top-level window coordinates (`outer_position` /
  `set_outer_position`) or arbitrary floating cursor windows. `restore_frame`,
  `position_content_point`, `screen_window_at`, and X11 `override_redirect` popup
  placement operate in full desktop coordinates on X11/XWayland, while native Wayland
  falls back to compositor placement and omits floating tab-drag preview images.
- **Real-desktop verification**: Container tests exercise key/IME models, font
  discovery/CJK fallback, FreeDesktop Trash, `/proc` metrics, menu geometry/painting,
  and headless `lavapipe` Vulkan rendering; live Wayland/X11 sessions are still
  required to verify Fcitx5/IBus candidate windows, clipboard ownership handoff,
  multi-monitor fractional scaling, and portal dialogs.
