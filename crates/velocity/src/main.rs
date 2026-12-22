//! Native editor and headless tools. Tests do not launch the native editor.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
mod annotation_commands;
mod annotations;
// The legacy in-App test modules have AppKit/macOS-specific fixtures. Windows
// and Linux exercise the production binary via separate headless tests.
#[cfg(test)]
mod alloc_count;
#[cfg(any(target_os = "macos", all(any(windows, target_os = "linux"), not(test))))]
mod app;
mod bench;
mod binary;
mod build;
mod bundled_syntax;
#[cfg(target_os = "macos")]
mod cjk_bench;
mod cli;
mod cli_stdin;
#[cfg(any(unix, windows))]
mod codec_process;
mod completion;
mod context_menu;
mod editing;
mod editor;
mod feature_bench;
#[cfg(test)]
mod feature_tests;
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: alloc_count::Counting = alloc_count::Counting;
#[cfg(all(target_os = "macos", not(test)))]
#[global_allocator]
static ALLOCATOR: vel_platform::allocator::EditorAllocator =
    vel_platform::allocator::EditorAllocator;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod field_chrome;
mod git_history;
mod git_ui;
#[cfg(unix)]
mod gui_launch;
#[cfg(windows)]
#[path = "windows_launch.rs"]
mod gui_launch;
mod html_ui;
mod image_decode;
mod instance;
mod instance_path;
#[cfg(windows)]
#[path = "instance/pipe.rs"]
mod instance_pipe;
mod instance_protocol;
mod intelligence;
mod intelligence_bench;
mod language;
mod large;
mod large_bench;
#[cfg(test)]
mod large_tests;
mod layout;
mod mouse_select;
mod open_requests;
mod panels;
mod parse_bench;
mod problems;
mod release;
mod remote_image;
mod report;
mod restore_io;
mod review_bench;
#[cfg(test)]
mod review_tests;
mod review_ui;
mod safe_mode;
mod session;
mod session_restore;
mod settings_reports;
mod settings_sync;
mod settings_ui;
mod shared_document;
mod shipped;
#[cfg(any(windows, test))]
mod startup_failure;
mod stats;
mod status_position;
#[cfg(test)]
mod test_keys;
#[cfg(test)]
#[path = "../../vel-build/tests/support/mod.rs"]
mod test_login;
#[cfg(test)]
mod test_timing;
mod theme_bench;
#[cfg(test)]
mod theme_tests;
mod theme_ui;
mod ui_language;
mod ui_text;
mod updates;
#[cfg(test)]
mod user_grammar_tests;
mod view;
mod vintage;
#[cfg(test)]
mod vintage_tests;
#[cfg(any(windows, target_os = "linux", test))]
mod windows_menu;
mod workbench;
mod workbench_bench;
#[cfg(test)]
mod workbench_tests;
mod workspace;
use cli::{Mode, Options};
use report::{Clock, Reporter, Watchdog, ms};
use serde_json::json;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime},
};
use vel_platform::Size;
use vel_platform::{Platform, WindowOptions};
use vel_text::Text;

fn main() {
    Platform::configure_process_allocator();
    let mut args = std::env::args_os().skip(1);
    let argument = args.next();
    if argument.as_deref() == Some(std::ffi::OsStr::new(vel_update::HELPER)) {
        if let Err(error) = vel_update::apply_update(args) {
            eprintln!("velocity: update failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    if argument.as_deref() == Some(std::ffi::OsStr::new(remote_image::REMOTE_HELPER)) {
        if args.next().is_some()
            || remote_image::helper(std::io::stdin().lock(), std::io::stdout().lock()).is_none()
        {
            std::process::exit(1);
        }
        return;
    }
    if argument.as_deref() == Some(std::ffi::OsStr::new(image_decode::HELPER)) {
        let ok = args
            .next()
            .filter(|_| args.next().is_none())
            .and_then(|path| image_decode::helper(Path::new(&path), std::io::stdout().lock()))
            .is_some();
        if !ok {
            std::process::exit(1);
        }
        return;
    }
    let entered = Instant::now();
    let wall = SystemTime::now();
    // A Windows GUI launch has no console: catch a panic here too, so either kind
    // of failure reaches startup_failure instead of vanishing with stderr.
    #[cfg(windows)]
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(entered, wall, gui_launch::Startup::take())
    }))
    .unwrap_or_else(|payload| {
        Err(format!(
            "internal error: {}",
            startup_failure::panic_message(payload.as_ref())
        ))
    });
    #[cfg(not(windows))]
    let result = run(entered, wall, gui_launch::Startup::take());
    if let Err(e) = result {
        eprintln!("velocity: {e}");
        #[cfg(windows)]
        startup_failure::report(&e);
        std::process::exit(1);
    }
}
#[cfg(target_os = "macos")]
struct NativeForwarder {
    relay: open_requests::Forwarder,
    data_dir: Option<std::path::PathBuf>,
    options: Options,
    reporter: Reporter,
}
#[cfg(target_os = "macos")]
impl vel_platform::AppHandler for NativeForwarder {
    fn into_windowless(self: Box<Self>) -> Option<Box<dyn vel_platform::AppHandler>> {
        // The relay has no editor workspace or rendering resources.
        Some(self)
    }

    fn on_start(&mut self, window: &vel_platform::WindowHandle) -> Result<(), String> {
        window.close();
        Ok(())
    }
    fn on_open_paths(
        &mut self,
        _window: &vel_platform::WindowHandle,
        paths: &[std::path::PathBuf],
    ) {
        self.relay.enqueue(paths.to_vec(), Instant::now());
    }
    fn on_finder_new_text_file(&mut self, window: &vel_platform::WindowHandle, directory: &Path) {
        // The profile's primary may be a different copy. A Finder Sync request
        // is bound to this executable and must not cross the profile socket.
        let result = (|| {
            let workspace = workspace::Workspace::new_empty(self.data_dir.clone(), None, true)?;
            let mut options = self.options.clone();
            options.forward_native_opens = false;
            let mut app = app::App::new(
                options,
                Clock::new(Instant::now(), SystemTime::now()),
                self.reporter.clone(),
                workspace,
                Arc::new(AtomicBool::new(false)),
                std::rc::Rc::new(std::cell::RefCell::new(session::Sessions::new(None))),
            );
            app.handle_finder_new_text_file(None, directory);
            window.new_window(WindowOptions::default(), app)?;
            Ok::<_, String>(())
        })();
        if let Err(error) = result {
            eprintln!("velocity: could not open a window for Finder New Text File: {error}");
        }
    }
    fn on_reopen(&mut self, _window: &vel_platform::WindowHandle) {
        self.relay.enqueue(vec![], Instant::now());
    }
    fn on_idle(&mut self, window: &vel_platform::WindowHandle) {
        match self.relay.poll(Instant::now()) {
            open_requests::ForwardPoll::Waiting => {}
            open_requests::ForwardPoll::Quit => window.quit(),
            open_requests::ForwardPoll::Failed(error) => {
                eprintln!("velocity: native open forwarding failed: {error}");
                window.quit();
            }
            open_requests::ForwardPoll::Primary { instance, paths } => {
                let result = (|| {
                    let data = self
                        .options
                        .data_dir
                        .clone()
                        .or_else(workspace::Workspace::default_data_dir);
                    let workspace = workspace::Workspace::new_empty(data, None, true)?;
                    let mut options = self.options.clone();
                    options.forward_native_opens = false;
                    let mut app = app::App::new(
                        options,
                        Clock::new(Instant::now(), SystemTime::now()),
                        self.reporter.clone(),
                        workspace,
                        Arc::new(AtomicBool::new(false)),
                        std::rc::Rc::new(std::cell::RefCell::new(session::Sessions::new(None))),
                    );
                    app.take_over_native_primary(instance)?;
                    if let Err(error) = app.open_received_paths(&paths) {
                        eprintln!("velocity: {error}");
                    }
                    if let Some(home) = std::env::var_os("HOME") {
                        match release::CrashStartup::for_home(Path::new(&home)) {
                            Ok(crash) => app.set_crash(Some(crash)),
                            Err(error) => {
                                eprintln!("velocity: crash reporting unavailable: {error}")
                            }
                        }
                    }
                    window.new_window(WindowOptions::default(), app)?;
                    Ok::<_, String>(())
                })();
                if let Err(error) = result {
                    eprintln!("velocity: native primary takeover failed: {error}");
                    window.quit();
                }
            }
        }
    }
    fn on_frame(&mut self, _context: &mut vel_platform::FrameContext<'_>) -> Result<(), String> {
        Ok(())
    }
}
fn run(entered: Instant, wall: SystemTime, gui: gui_launch::Startup) -> Result<(), String> {
    let update_ticket = std::env::var_os(vel_update::STARTUP).map(std::path::PathBuf::from);
    #[cfg(any(unix, all(windows, not(test))))]
    let update_recovered = std::env::var_os(vel_update::RECOVERY).is_some();
    // SAFETY: this is still startup, before any application threads or children.
    unsafe {
        std::env::remove_var(vel_update::STARTUP);
        std::env::remove_var(vel_update::RECOVERY);
    }
    // Developer tool: offscreen PNGs of real UI states; never creates a window.
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().map(String::as_str) == Some("--render-scenes") {
            return app::render_scenes::run(&args[1..]);
        }
        if args.first().map(String::as_str) == Some("--headless-cjk") {
            return cjk_bench::run();
        }
    }
    let args = std::env::args().skip(1);
    #[cfg(windows)]
    let args = args.skip(usize::from(gui.serve));
    let Some(mut options) = Options::parse(args)? else {
        print!("{}", cli::HELP);
        return Ok(());
    };
    #[cfg(windows)]
    startup_failure::arm(options.mode == Mode::Interactive);
    if options.version {
        println!("Velocity {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if options.bench_help {
        print!("{}", cli::BENCH_HELP);
        print!("{}", cli::PERF_HELP);
        return Ok(());
    }
    let headless_interactive = options.mode == Mode::HeadlessPerfStartupInteractive;
    let interactive_setup = options.mode == Mode::Interactive || headless_interactive;
    if headless_interactive && options.data_dir.is_none() {
        return Err("--headless-perf-startup-interactive requires --data-dir".into());
    }
    #[cfg(not(target_os = "macos"))]
    if headless_interactive {
        return Err("headless interactive startup requires macOS".into());
    }
    // Created before the start-up services so each of them appears on the timeline.
    let mut clock = Clock::new(entered, wall);
    clock.mark("options_parsed");
    let normal_data_dir = options
        .data_dir
        .clone()
        .or_else(workspace::Workspace::default_data_dir)
        .map(std::path::absolute)
        .transpose()
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let safe_profile = normal_data_dir
        .as_deref()
        .filter(|_| options.safe_mode)
        .map(safe_mode::profile);
    #[cfg(unix)]
    let inherited = if options.mode == Mode::Interactive {
        instance::Claim::inherited(
            safe_profile.as_deref().or(normal_data_dir.as_deref()),
            gui.claim.as_deref(),
        )
    } else {
        None
    };
    #[cfg(unix)]
    let gui_process = inherited.is_some() || update_ticket.is_some() || update_recovered;
    #[cfg(windows)]
    let gui_process = true;
    #[cfg(target_os = "macos")]
    let launch_services = !gui_process && options.launched_by_launch_services(parent_pid());
    #[cfg(not(target_os = "macos"))]
    let launch_services = false;
    // https://www.sublimetext.com/docs/safe_mode.html
    #[cfg(target_os = "macos")]
    if launch_services && Platform::option_held_at_launch() {
        options.safe_mode = true;
    }
    let data_dir = if options.safe_mode {
        options.restore_session = false;
        Some(safe_mode::profile(
            normal_data_dir
                .as_deref()
                .ok_or("safe mode requires a data directory")?,
        ))
    } else {
        normal_data_dir.clone()
    };
    clock.mark("paths_ready");
    let stdin = if options.mode == Mode::Interactive {
        cli_stdin::read(&options, launch_services, gui_process)?
    } else {
        None
    };
    let instance = if options.mode == Mode::Interactive {
        let mut request = instance::Request::new(&options, stdin.clone())?;
        request.confirm_delivery = !launch_services;
        if launch_services {
            // This startup probe may focus an existing window, but cannot substitute
            // for the Apple event that LaunchServices has yet to deliver to us.
            request.native_open = true;
            request.add = true;
            request.wait = false;
        }
        #[cfg(unix)]
        if request.wait && !gui_process && !launch_services {
            gui_launch::install_client_interrupt().map_err(|e| e.to_string())?;
            // Build 4126 restored terminal focus on wait completion.
            // https://www.sublimetext.com/download
            #[cfg(target_os = "macos")]
            if !request.stay && !request.background {
                request.return_pid = Platform::frontmost_pid();
            }
        }
        #[cfg(unix)]
        let entry = if let Some(claim) = inherited {
            if let Some(log) = gui.log
                && let Err(e) = gui_launch::capture_stderr(log)
            {
                eprintln!("velocity: could not rotate GUI stderr: {e}");
            }
            instance::Entry::Claimed(claim)
        } else {
            instance::Instance::enter(data_dir.as_deref(), &request)?
        };
        #[cfg(windows)]
        let entry = if gui.serve {
            let Some(claim) = instance::Instance::claim_startup(data_dir.as_deref())? else {
                return Ok(());
            };
            instance::Entry::Claimed(claim)
        } else {
            instance::Instance::enter(data_dir.as_deref(), &request)?
        };
        match entry {
            instance::Entry::Forwarded if launch_services => {
                // Retain the native event recipient until its actual paths are relayed.
                // This temporary receiver must never restore or overwrite the primary session.
                options.forward_native_opens = true;
                None
            }
            instance::Entry::Forwarded => return Ok(()),
            instance::Entry::Claimed(claim) => {
                // Finder/Dock launches must retain the process receiving Apple events.
                // See Options::launched_by_launch_services for the path-free heuristics.
                #[cfg(unix)]
                if !gui_process && !launch_services {
                    request.new_window = options.new_window;
                    let path = claim.path().to_owned();
                    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                    let mut command = gui_launch::gui_command(&exe, gui_launch::log_path(&path))
                        .map_err(|e| e.to_string())?;
                    claim.pass_to(&mut command);
                    if request.background {
                        command.arg("--background");
                    }
                    if options.safe_mode {
                        command.arg("--safe-mode");
                    }
                    if let Some(data) = &normal_data_dir {
                        command.arg("--data-dir").arg(data);
                    }
                    command.args([
                        "--width",
                        &options.width.to_string(),
                        "--height",
                        &options.height.to_string(),
                    ]);
                    if options.log_input {
                        command.arg("--log-input");
                    }
                    if let Some(output) = &options.output {
                        command
                            .arg("--output")
                            .arg(std::path::absolute(output).map_err(|e| e.to_string())?);
                    }
                    let mut child = command.spawn().map_err(|e| e.to_string())?;
                    claim.handoff();
                    let at = Instant::now();
                    loop {
                        match instance::Instance::forward(&path, &request)? {
                            instance::Forward::Submitted(result) => return result,
                            instance::Forward::NotRunning => {}
                        }
                        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                            return Err(format!(
                                "native application exited before accepting files: {status}"
                            ));
                        }
                        if at.elapsed() > std::time::Duration::from_secs(30) {
                            return Err("native application did not open its local socket".into());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                Some(claim.listen().map_err(|e| e.to_string())?)
            }
        }
    } else {
        None
    };
    clock.mark("instance_ready");
    let flush_replies = instance.is_some() || options.forward_native_opens;
    let crash = if options.mode == Mode::Interactive && !options.forward_native_opens {
        match release::CrashStartup::install() {
            Ok(crash) => Some(crash),
            Err(error) => {
                eprintln!("velocity: local crash reporting unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    clock.mark("crash_ready");
    let workspace_data = if options.safe_mode
        && !options.forward_native_opens
        && options.mode == Mode::Interactive
    {
        Some(
            safe_mode::fresh_run(data_dir.as_deref().expect("safe profile"))
                .map_err(|e| e.to_string())?,
        )
    } else {
        data_dir.clone()
    };
    let restore_safety = if options.mode == Mode::Interactive
        && !options.safe_mode
        && !options.forward_native_opens
        // A failed trial must not leave a restore guard that quarantines the
        // checkpoint when the previous version restarts.
        && update_ticket.is_none()
        && let Some(data) = &data_dir
    {
        safe_mode::protect(
            data,
            crash.as_ref().map_or(&[][..], |c| c.pending.as_slice()),
        )
    } else {
        safe_mode::Startup::default()
    };
    if let Some(warning) = &restore_safety.warning {
        eprintln!("velocity: {warning}");
        if options.mode == Mode::Interactive {
            report::append_diagnostics("session.log", std::slice::from_ref(warning));
        }
    }
    clock.mark("restore_guard_ready");
    let reporter = Reporter::for_options(&options, entered)?;
    clock.mark("reporter_ready");
    let _watchdog = options
        .mode
        .automatic()
        .then(|| Watchdog::start(options.timeout_seconds, reporter.clone()));
    clock.attach(reporter.clone())?;
    clock.mark("instrumentation_ready");
    let result = (|| {
        #[cfg(target_os = "macos")]
        if options.forward_native_opens {
            // This recipient owns no editor/session/renderer. Close its native host
            // before orderFront and let the closed-window timer pump the relay.
            return Platform::run(NativeForwarder {
                relay: open_requests::Forwarder::new(data_dir.clone(), Instant::now()),
                data_dir: data_dir.clone(),
                options: options.clone(),
                reporter: reporter.clone(),
            });
        }
        if options.mode == Mode::HeadlessLargeFiles {
            return large_bench::run(&reporter, &options);
        }
        if matches!(
            options.mode,
            Mode::HeadlessPerfStartup
                | Mode::HeadlessPerfFile
                | Mode::HeadlessPerfTyping
                | Mode::HeadlessPerfScroll
                | Mode::HeadlessPerfLarge
                | Mode::HeadlessPerfHighlight
                | Mode::HeadlessPerfFind
                | Mode::HeadlessPerfGoto
        ) {
            #[cfg(target_os = "macos")]
            return app::performance_bench::run(options, clock, &reporter);
            #[cfg(not(target_os = "macos"))]
            return Err("headless comparison benchmarks require macOS".into());
        }
        if options.mode == Mode::HeadlessTheme {
            return theme_bench::run(&reporter, &options);
        }
        if options.mode == Mode::HeadlessReviewHistory {
            return review_bench::history(&reporter, &options);
        }
        if options.mode == Mode::HeadlessIntelligence {
            return intelligence_bench::run(&reporter, &options);
        }
        #[cfg(target_os = "macos")]
        if options.mode == Mode::Intelligence {
            vel_platform::display_status().check()?;
            let done = Arc::new(AtomicBool::new(false));
            let native = intelligence_bench::Native::new(&options, reporter.clone(), done.clone())?;
            Platform::run_with_options(
                WindowOptions {
                    title: "Velocity Intelligence Measurement".into(),
                    size: Size {
                        width: options.width as f64,
                        height: options.height as f64,
                    },
                    ..Default::default()
                },
                native,
            )?;
            if !done.load(Ordering::Acquire) {
                return Err("intelligence benchmark ended early".into());
            }
            return Ok(());
        }
        if options.mode == Mode::HeadlessParse {
            return parse_bench::run(&reporter, &options);
        }
        if options.mode == Mode::HeadlessFeatures {
            return feature_bench::run(&reporter, &options);
        }
        if options.mode == Mode::HeadlessWorkbench {
            return workbench_bench::run(&reporter, &options);
        }
        // Benchmarks need a frame they can time, so they refuse an asleep display or a
        // locked screen instead of hanging. An interactive launch (from a terminal over
        // SSH, or another app while the screen is locked) starts anyway; its window
        // presents when the display wakes.
        if options.mode.automatic() && options.mode != Mode::Headless && !headless_interactive {
            vel_platform::display_status().check()?;
            clock.mark("display_preflight_passed");
        }
        let (text, source) = if options.restore_session {
            (Text::new(), "restored session".into())
        } else if interactive_setup || matches!(options.mode, Mode::Open | Mode::LargeFiles) {
            (
                Text::new(),
                "empty document; files opened through vel-fileio".into(),
            )
        } else {
            load(options.file.as_deref(), options.lines)?
        };
        clock.mark("text_loaded");
        reporter.emit(json!({"kind":"document","source":source,"bytes":text.len_bytes(),"lines":text.len_lines(),"line_limit":options.lines,"engine":"vel_text::Text","mode_automatic":options.mode.automatic()}))?;
        reporter.rss(
            "after_load",
            json!({"bytes":text.len_bytes(),"lines":text.len_lines()}),
        )?;
        if options.mode == Mode::Headless {
            return headless(&reporter, text, options.carets);
        }
        let done = Arc::new(AtomicBool::new(false));
        #[cfg(any(windows, target_os = "linux"))]
        if options.mode != Mode::Interactive {
            return Err("native presentation measurements require macOS".into());
        }
        #[cfg(any(target_os = "macos", all(any(windows, target_os = "linux"), not(test))))]
        {
            let mut phases =
                report::StartupPhases::new(entered, interactive_setup && reporter.is_enabled());
            phases.mark("interactive_setup_begin");
            let mut app_options = options.clone();
            if headless_interactive {
                // Session selection and the App constructor must see the live mode.
                app_options.mode = Mode::Interactive;
            }
            let mut window = WindowOptions {
                title: "Velocity".into(),
                size: Size {
                    width: options.width as f64,
                    height: options.height as f64,
                },
                ..Default::default()
            };
            let session_data = workspace_data.as_deref().filter(|_| {
                !options.forward_native_opens
                    && !options.safe_mode
                    && !restore_safety.keep_original_closed
                    && (interactive_setup || options.restore_session)
            });
            // Static stage markers: if anything below panics, the crash report's
            // last log lines show how far recovery got.
            if let Some(crash) = &crash {
                crash
                    .reporter
                    .record(vel_crash::Level::Info, "session restore started");
            }
            let sessions = std::rc::Rc::new(std::cell::RefCell::new(if interactive_setup {
                session::Sessions::new_for_startup(session_data)
            } else {
                session::Sessions::new(session_data)
            }));
            if let Some(crash) = &crash {
                crash
                    .reporter
                    .record(vel_crash::Level::Info, "session restore finished");
            }
            if options.mode == Mode::Interactive
                && instance.is_some()
                && let Some(data) = session_data
            {
                sessions.borrow_mut().updates = Some(updates::Updates::new(
                    data.to_owned(),
                    entered,
                    update_ticket,
                    update_recovered,
                ));
            }
            let mut restored_ui = None;
            let restored = sessions.borrow().restored.clone();
            let reserved = sessions.borrow_mut().reserve_recovered();
            let selected = open_requests::restored_window(&restored, &app_options);
            let first = selected.map(|index| restored.windows[index].clone());
            phases.mark("session_loaded");
            let project = options.project.clone().or_else(|| {
                first
                    .as_ref()
                    .and_then(|w| w.project.as_ref())
                    .filter(|p| p.is_file())
                    .cloned()
            });
            // Resources, settings, keymaps, syntax and themes load on a worker while this
            // thread starts AppKit: the accent query below is AppKit's first use (42 ms
            // headless on an M1 Pro), and NSApplication's setup follows. Both used to
            // run after the configuration, one after the other.
            let configuration = workspace::Workspace::configure_startup(
                workspace_data.clone(),
                project.clone(),
                interactive_setup,
                report::StartupPhases::for_thread(
                    entered,
                    interactive_setup && reporter.is_enabled(),
                    "configuration",
                ),
            );
            // DX12 device, shader pipeline and pipeline cache creation takes
            // several hundred milliseconds on a hybrid-GPU laptop because wgpu
            // exposes every adapter before choosing one. Preparing it on a
            // worker overlaps the configuration load and window setup; the
            // first renderer takes the result in `GpuContext::for_surface`.
            #[cfg(any(windows, target_os = "linux"))]
            vel_render::prewarm_renderer(&workspace_data.as_ref().map_or_else(
                || std::env::temp_dir().join("velocity-renderer-cache"),
                |data| data.join("Cache/Renderer"),
            ));
            // Creating the first window needs COM; entering the apartment here
            // overlaps its one-time load with the configuration worker and the
            // GPU prewarm already running.
            #[cfg(windows)]
            Platform::prepare_ui()?;
            // The startup workspace compiles the current appearance's theme, keyed by the
            // system accent. Reading both first lets on_start reuse the theme instead of
            // compiling again.
            field_chrome::refresh_system_accent();
            phases.mark("system_accent_read");
            #[cfg(target_os = "macos")]
            if !headless_interactive {
                Platform::prepare_application(!options.background)?;
                phases.mark("nsapplication_prepared");
            }
            let text = if stdin.is_some() { Text::new() } else { text };
            let initial_workspace = match configuration {
                Ok(configuration) => workspace::Workspace::new_for_startup_with(
                    text,
                    workspace_data.clone(),
                    project.clone(),
                    interactive_setup,
                    configuration,
                    &mut phases,
                ),
                Err(_) => workspace::Workspace::new_for_startup(
                    text,
                    workspace_data.clone(),
                    project.clone(),
                    interactive_setup,
                    &mut phases,
                ),
            };
            let mut workspace = match initial_workspace {
                Ok(workspace) => workspace,
                Err(e) if project.is_some() || first.is_some() => {
                    let mut workspace = workspace::Workspace::new_for_startup(
                        Text::new(),
                        workspace_data.clone(),
                        None,
                        interactive_setup,
                        &mut phases,
                    )?;
                    workspace.messages.push(format!(
                        "{}: {e}",
                        project.as_deref().map_or_else(
                            || "Session project".into(),
                            |path| path.display().to_string()
                        )
                    ));
                    workspace
                }
                Err(e) => return Err(e),
            };
            clock.mark("workspace_configured");
            workspace.recent_files = restored.recent_files.clone();
            workspace.restore_original = sessions.borrow().original.clone();
            workspace.recent_folders = restored.recent_folders.clone();
            workspace.recent_projects = restored.recent_projects.clone();
            if let Some(path) = workspace.project_path().map(Path::to_owned) {
                workbench::remember(&mut workspace.recent_projects, path);
            }
            // Persist what recovery had to report before the UI consumes it, so a
            // session problem leaves a trace the user can hand back to us.
            let recovered = std::mem::take(&mut sessions.borrow_mut().messages);
            if options.mode == Mode::Interactive {
                report::append_diagnostics("session.log", &recovered);
            }
            workspace.messages.extend(recovered);
            if let Some(window) = &first {
                if let Err(e) = workspace.restore_window(window, &restored.documents) {
                    workspace.messages.push(format!("Session restore: {e}"));
                    if let Some(updates) = sessions.borrow_mut().updates.as_mut() {
                        updates.fail_startup();
                    }
                } else {
                    restored_ui = Some(window.clone());
                }
            } else if interactive_setup
                && !options.safe_mode
                && let Some(project) = &options.project
            {
                let recovery = vel_session::load_project_workspace(project, data_dir.as_deref());
                workspace.messages.extend(recovery.messages);
                if let Some(window) = recovery.session.windows.first() {
                    if let Err(e) = workspace.restore_window_from(
                        window,
                        &recovery.session.documents,
                        recovery.source.as_deref(),
                    ) {
                        workspace.messages.push(e);
                    } else {
                        restored_ui = Some(window.clone());
                    }
                }
            }
            phases.mark("windows_restored");
            if let Some(input) = &stdin {
                workspace.open_stdin(input.as_bytes())?;
            }
            if interactive_setup || matches!(options.mode, Mode::Open | Mode::LargeFiles) {
                let mut panels = panels::Panels::new(&workspace, false);
                let locations = options
                    .files
                    .iter()
                    .filter(|location| location.path != Path::new("-"))
                    .cloned();
                for location in locations {
                    if let Err(failure) =
                        open_requests::open_location(&mut workspace, &mut panels, location)
                    {
                        if interactive_setup {
                            workspace.startup_open_failures.push(failure);
                        } else {
                            workspace.messages.push(failure.diagnostic());
                        }
                    }
                }
            } else if !options.restore_session {
                let path = options
                    .file
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "sample.rs".into());
                let syntax = vel_highlight::detect_syntax(
                    &workspace.assets.syntaxes,
                    &path,
                    &workspace.editor().text.line(0).to_string(),
                    None,
                )
                .unwrap_or_else(|| workspace.assets.syntaxes.find_syntax_plain_text())
                .name
                .clone();
                workspace.set_file_type(&syntax)?;
            }
            if options.groups > 1 {
                workbench::configure_groups(&mut workspace, options.groups)?;
            }
            phases.mark("locations_opened");
            clock.mark("startup_document_configured");
            window.title = workspace.window_title();
            let mut app = app::App::new(
                app_options,
                clock,
                reporter.clone(),
                workspace,
                Arc::clone(&done),
                sessions,
            );
            if let Some(window) = &restored_ui {
                app.restore_ui(window);
            }
            if let Some(index) = selected {
                app.restore_session_id(reserved[index]);
            }
            // The selected recovery keeps its reserved live ID. Restore every other window
            // exactly once, including when the explicit project matched a non-first window.
            app.restore_remaining_reserved(restored.windows, reserved, selected);
            app.set_instance(instance);
            app.set_crash(crash);
            app.set_restore_safety(restore_safety);
            phases.mark("interactive_setup_ready");
            phases.emit(&reporter)?;
            if headless_interactive {
                return app.report_headless_interactive_startup();
            }
            // The CLI that launched this process has usually forwarded its files by
            // now: open them before AppKit starts, so their highlighting runs while the
            // window is created and the first frame shows them.
            if app.accept_startup_requests() {
                window.title = app.window_title();
            }
            #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
            if options.mode == Mode::Interactive
                && let Some(path) = report::memory_guard_log_path()
            {
                Platform::set_memory_guard_log_path(path);
            }
            Platform::run_with_options(window, app)?;
            if options.mode == Mode::Interactive {
                done.store(true, Ordering::Release);
            }
        }
        #[cfg(not(any(target_os = "macos", all(any(windows, target_os = "linux"), not(test)))))]
        {
            let _ = (&clock, &text, &workspace_data);
            Platform::run_with_options(WindowOptions::default(), Unsupported)?;
        }
        if !done.load(Ordering::Acquire) {
            return Err("native loop returned before completion".into());
        }
        Ok(())
    })();
    if flush_replies {
        instance::finish_replies();
    }
    if let Err(e) = &result {
        let _ = reporter.emit(json!({"kind":"error","stage":"run","message":e,"complete":false}));
    }
    result
}
#[cfg(target_os = "macos")]
fn parent_pid() -> u32 {
    // SAFETY: getppid has no arguments, borrowed pointers, or other preconditions.
    unsafe { libc::getppid() as u32 }
}
fn load(path: Option<&Path>, limit: usize) -> Result<(Text, String), String> {
    if let Some(path) = path {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let text = if limit == 0 {
            Text::from_reader(file).map_err(|e| e.to_string())?
        } else {
            let mut content = String::new();
            let mut reader = BufReader::new(file);
            for _ in 0..limit {
                if reader.read_line(&mut content).map_err(|e| e.to_string())? == 0 {
                    break;
                }
            }
            Text::from(content.as_str())
        };
        Ok((text, path.display().to_string()))
    } else {
        let count = if limit == 0 { 5000 } else { limit };
        let sample: Vec<_> = include_str!("../fixtures/sample.rs").lines().collect();
        let content = sample
            .iter()
            .cycle()
            .take(count)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        Ok((
            Text::from(content.as_str()),
            "bundled sample (repeated to 5000 lines by default)".into(),
        ))
    }
}
fn headless(reporter: &Reporter, text: Text, carets: usize) -> Result<(), String> {
    let mut editor = editor::Editor::new(text);
    let mut view = view::View::new(
        Size {
            width: 1200.,
            height: 800.,
        },
        7.8,
        12.,
    );
    install_carets(&mut editor, carets);
    let mut samples = Vec::new();
    for i in 0..50 {
        let at = Instant::now();
        type_through_keymap(
            &mut editor,
            match i % 8 {
                0 => "你",
                1 => "🦀",
                2 => "é",
                3 => "\n",
                _ => "x",
            },
        )?;
        let scene = view.scene(&editor);
        std::hint::black_box(scene);
        samples.push(ms(at.elapsed()));
    }
    let before = editor.text.clone();
    editor.command(vel_platform::Command::Undo);
    editor.command(vel_platform::Command::Redo);
    if before != editor.text {
        return Err("headless undo/redo mismatch".into());
    }
    reporter.emit(json!({"kind":"headless_summary","edit_and_scene_cpu_ms":stats::summarize(&samples),"samples":samples.len(),"carets":carets,"path":"keymap -> command -> vel-buffer -> CPU scene","gui_started":false,"gpu_started":false,"text_bytes":editor.text.len_bytes(),"text_lines":editor.text.len_lines()}))?;
    reporter.rss("headless_after_edits", json!({}))?;
    reporter.emit(json!({"kind":"complete","complete":true}))
}
fn install_carets(editor: &mut editor::Editor, count: usize) {
    use vel_buffer::{Region, Selection};
    if count == 1000 && editor.text.len_lines() < count {
        editor.buffer = vel_buffer::Buffer::new("workload\n".repeat(count));
        editor.id = editor.buffer.new_view();
        editor.sync();
    }
    let selections =
        Selection::from_regions((0..count).map(|row| Region::caret(editor.text.line_to_byte(row))));
    editor.set_selection(selections);
}
fn type_through_keymap(editor: &mut editor::Editor, text: &str) -> Result<(), String> {
    for character in text.chars() {
        let name = match character {
            '\n' => "enter".into(),
            '\t' => "tab".into(),
            c => c.to_string(),
        };
        let key = vel_config::keymap::Key::parse(&name)?;
        if !editor.key(&key)? {
            editor.run("insert", &json!({"characters":character.to_string()}))?;
        }
    }
    Ok(())
}
#[cfg(not(any(target_os = "macos", all(any(windows, target_os = "linux"), not(test)))))]
struct Unsupported;
#[cfg(not(any(target_os = "macos", all(any(windows, target_os = "linux"), not(test)))))]
impl vel_platform::AppHandler for Unsupported {
    fn on_frame(&mut self, _: &mut vel_platform::FrameContext<'_>) -> Result<(), String> {
        unreachable!()
    }
}
fn app_scene_translate(scene: &mut vel_render::scene::Scene, x: f64, y: f64) {
    let shift = |r: &mut vel_platform::Rect| {
        r.x += x;
        r.y += y;
    };
    for layer in &mut scene.layers {
        for surface in &mut layer.surfaces {
            let (rect, clip) = surface.bounds_mut();
            shift(rect);
            shift(clip);
        }
        for contour in &mut layer.contours {
            shift(&mut contour.clip);
            contour.offset.x += x;
            contour.offset.y += y;
        }
        for rect in &mut layer.rects {
            shift(&mut rect.rect);
            shift(&mut rect.clip);
        }
        for shadow in &mut layer.shadows {
            shift(&mut shadow.rect);
            shift(&mut shadow.clip);
        }
        for underline in &mut layer.underlines {
            shift(&mut underline.rect);
            shift(&mut underline.clip);
        }
        for text in layer.text.iter_mut().chain(layer.glow.iter_mut()) {
            text.x += x as f32;
            text.baseline += y as f32;
            shift(&mut text.clip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bundled_sample_is_self_contained_and_exactly_five_thousand_lines() {
        let (text, _) = load(None, 0).unwrap();
        assert_eq!(text.len_lines(), 5000);
        assert!(text.to_string().contains("你好"));
        assert_eq!(load(None, 3).unwrap().0.len_lines(), 3);
    }
    #[test]
    fn explicit_missing_file_is_an_error() {
        assert!(load(Some(Path::new("/nonexistent/velocity-input.rs")), 0).is_err());
    }
}
