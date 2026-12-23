//! Memory soak: repeating real workloads must return the heap to its baseline.
//!
//! These count live heap bytes with the test allocator (`alloc_count`), so they run
//! alone and are ignored by the ordinary suite:
//! `cargo test --release -p velocity --bin velocity -- --ignored --test-threads=1 memory_soak`.
//! A workload runs once to warm bounded caches, then many times; the steady state may
//! not grow by more than a small slack, whatever the per-iteration peak was.
use super::*;
use crate::alloc_count::{allocation_calls, live_bytes, peak_bytes, reset_peak};
use vel_buffer::{Region, Selection};
use vel_text::Text;

pub(super) const MIB: isize = 1024 * 1024;

pub(super) fn app() -> App {
    app_with_text(Text::new())
}

fn app_with_text(text: Text) -> App {
    let options = Options::default();
    let mut workspace = Workspace::new(text, None, None, false).unwrap();
    workspace.wait_resources();
    let mut a = App::new(
        options.clone(),
        Clock::new(Instant::now(), std::time::SystemTime::now()),
        Reporter::for_options(&options, Instant::now()).unwrap(),
        workspace,
        Arc::new(AtomicBool::new(false)),
        std::rc::Rc::new(std::cell::RefCell::new(crate::session::Sessions::new(None))),
    );
    a.panels.side_visible = false;
    a.sync_active_view();
    a
}

#[test]
fn two_apps_keep_text_pixels_when_fonts_are_shared() {
    fn pixels(app: &mut App, fonts: Fonts) -> Vec<u8> {
        app.reload_font_views(fonts, 1.);
        let scene = app.scene();
        assert!(
            scene
                .layers
                .iter()
                .any(|layer| { layer.text.iter().any(|run| run.text.contains("let shared")) })
        );
        vel_render::snapshot::text_rgba(&scene, app.fonts.as_mut().unwrap(), 640, 360, 1.).unwrap()
    }
    let text = Text::from_str("let shared = 42;\n");
    let mut first = app_with_text(text.clone());
    let mut second = app_with_text(text);
    let before = pixels(&mut first, Fonts::load().unwrap());
    assert_eq!(pixels(&mut first, Fonts::load_shared().unwrap()), before);
    assert_eq!(pixels(&mut second, Fonts::load_shared().unwrap()), before);
}

pub(super) fn named(a: &mut App, name: &str, args: Value) {
    a.run_named(None, name, &args);
}

/// Painted frames after which the theme has swept every widget that is no longer
/// drawn (`SWEEP_AGE` + `SWEEP_EVERY` in vel-ui's theme).
const THEME_SWEEP_FRAMES: usize = 361;

/// Lets workers publish and retire what they hold, then reads the live heap.
///
/// Two things made the old reading (two samples 50 ms apart within 64 KiB) drift up
/// across cycles: analysis threads of just-closed tabs were still retiring their
/// last job, slowly enough to pass that test, and the theme sweeps a closed tab's
/// widget state only after 240 painted frames, which a cycle of a few frames never
/// reaches. This paints frames until the theme's sweep has run, then requires four
/// samples over 150 ms within 16 KiB. The 30 s limit only bounds a heap that never
/// settles (a loaded machine can keep a worker from retiring its memory for seconds).
pub(super) fn settled(a: &mut App) -> isize {
    let limit = Instant::now() + Duration::from_secs(30);
    let step = |a: &mut App| {
        a.poll_workspace_model();
        a.panels.poll(&mut a.workspace, 0..0);
        a.sync_active_view();
        let _ = a.scene();
    };
    for _ in 0..THEME_SWEEP_FRAMES {
        step(a);
    }
    let mut samples = vec![live_bytes()];
    while Instant::now() < limit {
        step(a);
        std::thread::sleep(Duration::from_millis(50));
        samples.push(live_bytes());
        let recent = &samples[samples.len().saturating_sub(4)..];
        if recent.len() == 4
            && recent.iter().max().unwrap() - recent.iter().min().unwrap() < 16 * 1024
        {
            return *recent.last().unwrap();
        }
    }
    *samples.last().unwrap()
}

/// Closes the active sheet without a save prompt.
pub(super) fn discard(a: &mut App) {
    a.close_decisions
        .push_back(tab_adapter::CloseDecision::Discard);
    named(a, "close_file", json!({}));
    a.close_decisions.clear();
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "process-wide footprint: run the memory soaks serially"]
fn memory_soak_long_lines_release_physical_footprint_on_close() {
    use std::io::Write;

    // The magazine allocator before macOS 26 keeps large blocks itself; this
    // measures the mappings used under xzone malloc.
    if !vel_platform::allocator::maps_large_blocks() {
        eprintln!("skipped: this allocator keeps large blocks in malloc");
        return;
    }

    const LINE_BYTES: usize = 3 * MIB as usize;
    const SLACK: u64 = 40 * MIB as u64;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long-lines.txt");
    {
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let pattern = b"function example(a,b){return a+b;} ";
        for _ in 0..5 {
            for _ in 0..(LINE_BYTES - 1) / pattern.len() {
                file.write_all(pattern).unwrap();
            }
            file.write_all(&pattern[..(LINE_BYTES - 1) % pattern.len()])
                .unwrap();
            file.write_all(b"\n").unwrap();
        }
        file.flush().unwrap();
    }

    let footprint = || vel_platform::metrics::phys_footprint_bytes().unwrap();
    let mut a = app();
    settled(&mut a);
    let before = footprint();
    named(&mut a, "open_file", json!({ "file": path }));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        a.poll_workspace_model();
        a.sync_active_view();
        let _ = a.scene();
        let tab = &a.workspace.tabs[a.workspace.active];
        let language = tab.editor.language.borrow();
        if tab.loading.is_none() && !language.as_ref().is_some_and(|l| l.busy()) {
            assert_eq!(tab.editor.text.len_bytes(), 5 * LINE_BYTES);
            break;
        }
        assert!(Instant::now() < deadline, "file did not finish opening");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Fixed narrow wrap stresses the segment buffers even with streamed long
    // lines. The default wrap width can keep this fixture below the budget.
    let editor = a.workspace.editor_mut();
    editor.settings.set(Layer::View, "word_wrap", json!(true));
    editor.settings.set(Layer::View, "wrap_width", json!(16));
    editor
        .settings
        .set(Layer::View, "wrap_width_style", json!("fixed"));
    editor.refresh_policy();
    a.sync_active_view();
    let _ = a.scene();
    assert!(a.workspace.editor().layout.borrow().wrapped());
    let open = footprint();
    discard(&mut a);
    let closed = Instant::now();
    assert!(a.workspace.editor().text.is_empty());
    loop {
        let after = footprint();
        let elapsed = closed.elapsed();
        if after <= before + SLACK || elapsed >= Duration::from_secs(5) {
            eprintln!("long lines: {before} before, {open} open, {after} after {elapsed:?}");
            assert!(
                after <= before + SLACK,
                "physical footprint stayed above baseline +40 MiB for 5 seconds"
            );
            break;
        }
        a.poll_workspace_model();
        a.panels.poll(&mut a.workspace, 0..0);
        a.sync_active_view();
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[track_caller]
fn assert_flat(label: &str, base: isize, after: isize, slack: isize) {
    let grown = after - base;
    eprintln!(
        "{label}: baseline {:.1} MiB, after {:.1} MiB, grown {:+.2} MiB",
        base as f64 / MIB as f64,
        after as f64 / MIB as f64,
        grown as f64 / MIB as f64
    );
    assert!(
        grown <= slack,
        "{label}: the heap grew {:+.2} MiB over the soak (limit {:.2} MiB)",
        grown as f64 / MIB as f64,
        slack as f64 / MIB as f64
    );
}

/// A 1 MB document, many-caret edits and their undo, then the tab closes.
fn document_cycle(a: &mut App, text: &str) {
    named(a, "new_file", json!({}));
    named(a, "insert", json!({"characters": text}));
    named(a, "select_all", json!({}));
    named(a, "split_selection_into_lines", json!({}));
    named(a, "insert", json!({"characters": "x"}));
    named(a, "undo", json!({}));
    named(a, "redo", json!({}));
    named(a, "undo", json!({}));
    named(a, "single_selection", json!({}));
    let _ = a.scene();
    discard(a);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_documents_and_many_caret_edits_return_to_baseline() {
    let text = "alpha bravo charlie delta echo\n".repeat(33_000);
    let mut a = app();
    document_cycle(&mut a, &text);
    let base = settled(&mut a);
    for _ in 0..20 {
        document_cycle(&mut a, &text);
    }
    let after = settled(&mut a);
    assert_flat("documents", base, after, 4 * MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_huge_single_line_paste_returns_to_baseline() {
    let line = "网关".repeat(350_000);
    let mut a = app();
    let cycle = |a: &mut App| {
        named(a, "new_file", json!({}));
        a.handle_text_input(
            None,
            TextInput::Insert {
                text: line.clone(),
                replacement: None,
            },
        );
        a.workspace.editor_mut().sync();
        let _ = a.scene();
        named(a, "move_to", json!({"to": "eof"}));
        let _ = a.scene();
        discard(a);
    };
    cycle(&mut a);
    let base = settled(&mut a);
    for _ in 0..10 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    assert_flat("huge line", base, after, 4 * MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_many_open_tabs_closed_together_return_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..200)
        .map(|i| {
            let path = dir.path().join(format!("file{i}.rs"));
            std::fs::write(&path, format!("fn item_{i}() {{ let value_{i} = {i}; }}\n")).unwrap();
            path
        })
        .collect();
    let mut a = app();
    let cycle = |a: &mut App| {
        for path in &paths {
            named(a, "open_file", json!({"file": path}));
        }
        let _ = settled(a);
        named(a, "close_all", json!({}));
    };
    cycle(&mut a);
    let base = settled(&mut a);
    for _ in 0..5 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    // Before the fixes each cycle kept ~0.8 MiB: parked views of bulk-closed sheets,
    // per-widget theme state of closed tabs and a telemetry record per open.
    assert_flat("200 files", base, after, MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_painted_tabs_closed_one_by_one_and_together_return_to_baseline() {
    let mut a = app();
    let cycle = |a: &mut App| {
        for _ in 0..200 {
            named(a, "new_file", json!({}));
            named(
                a,
                "insert",
                json!({"characters": "fn item() { let value = 1; }\n"}),
            );
            let _ = a.scene();
            discard(a);
        }
        for _ in 0..200 {
            named(a, "new_file", json!({}));
            named(
                a,
                "insert",
                json!({"characters": "fn item() { let value = 1; }\n"}),
            );
        }
        let _ = a.scene();
        for _ in 0..400 {
            a.close_decisions
                .push_back(tab_adapter::CloseDecision::Discard);
        }
        named(a, "close_all", json!({}));
        a.close_decisions.clear();
    };
    cycle(&mut a);
    let base = settled(&mut a);
    for _ in 0..5 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    // Before the fixes: +3.5 MiB (theme state of painted, closed tabs) plus +3 MiB
    // (views of tabs closed by close_all) over these five cycles.
    assert!(
        a.sheet_views.len() <= a.workspace.tabs.len(),
        "{} parked views for {} tabs",
        a.sheet_views.len(),
        a.workspace.tabs.len()
    );
    assert_flat("painted tabs", base, after, MIB);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_pressure_releases_cjk_and_image_caches_without_changing_output() {
    use vel_render::scene::{Image, ImageQuad, Scene, Surface};

    let mut cjk = String::new();
    for i in 0..4096 {
        cjk.push(char::from_u32(0x4e00 + i).unwrap());
        if i % 64 == 63 {
            cjk.push('\n');
        }
    }
    let mut a = app_with_text(Text::from(cjk.as_str()));
    // A blinking caret changes its alpha between the two compared frames whenever the
    // trim takes longer than a blink phase on a slow CI runner.
    a.workspace
        .editor_mut()
        .settings
        .set(Layer::View, "caret_style", json!("solid"));
    a.sync_active_view();
    let original = a.workspace.tabs[a.workspace.active].sheet;
    let size = Size {
        width: 1400.,
        height: 1200.,
    };
    a.resize_views(size, 1.);
    let image = |id, side| {
        Arc::new(Image {
            id,
            width: side,
            height: side,
            logical_size: [side as f32; 2],
            rgba: vec![180; side as usize * side as usize * 4].into(),
        })
    };

    // Simulate completed decodes in three real parked tabs. Their view state
    // must survive pressure even though their pixels can be released.
    for id in 1..=3 {
        a.workspace.new_file().unwrap();
        a.sync_active_view();
        a.view.image_preview.set_test_image(image(id, 512));
        a.view.scroll_x = id as f64;
    }
    a.workspace
        .select(a.workspace.sheet_index(original).unwrap());
    a.sync_active_view();
    let mut fonts = Fonts::load_named("PingFang SC")
        .or_else(|_| Fonts::load())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    // Complete any asynchronous cascade lookup before comparing frames.
    loop {
        for line in cjk.lines() {
            fonts.shape(line, 13.);
        }
        if !fonts.fallback_pending() {
            break;
        }
        assert!(Instant::now() < deadline, "font cascade did not settle");
        std::thread::sleep(Duration::from_millis(1));
        fonts.poll_fallbacks();
    }
    assert!(fonts.document_cache_bytes().0 > 0);
    a.fonts = Some(fonts);
    a.sync_active_view();
    a.renderer = Renderer::offscreen(size.width as u32, size.height as u32)
        .inspect_err(|err| eprintln!("skipped pixel readback: no Metal adapter ({err})"))
        .ok();

    let pictures: Vec<_> = (4..=6).map(|id| image(id, 32)).collect();
    let scene = |app: &mut App| {
        let mut scene = app.scene();
        scene.layers.push(SceneLayer {
            surfaces: pictures
                .iter()
                .enumerate()
                .map(|(i, image)| {
                    let rect = Rect {
                        x: 4. + i as f64 * 34.,
                        y: 32.,
                        width: 32.,
                        height: 32.,
                    };
                    Surface::Image(ImageQuad {
                        image: image.clone(),
                        rect,
                        clip: rect,
                        source: [0., 0., 32., 32.],
                        color: [1.; 4],
                    })
                })
                .collect(),
            ..Default::default()
        });
        scene
    };
    let render = |a: &mut App, scene: &Scene| {
        a.renderer.as_mut().map(|renderer| {
            renderer
                .render_rgba(scene, a.fonts.as_mut().unwrap(), 1.)
                .unwrap()
        })
    };
    // Prime window geometry and theme, and let time-driven state (the tab strip's slide
    // after the selection change) finish, so only the trim can change the next frame.
    // A slow CI runner otherwise captured the "before" scene mid-animation.
    let before_scene = {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = format!("{:?}", scene(&mut a));
        loop {
            std::thread::sleep(Duration::from_millis(40));
            let next = scene(&mut a);
            let text = format!("{next:?}");
            if text == last {
                break next;
            }
            assert!(Instant::now() < deadline, "the scene never settled");
            last = text;
        }
    };
    let before_pixels = render(&mut a, &before_scene);
    let parked: Vec<_> = a
        .sheet_views
        .iter()
        .map(|(&sheet, view)| (sheet, view.scroll_x))
        .collect();
    let before = live_bytes();
    a.trim_memory(memory::Trim::Pressure);
    let after = live_bytes();
    eprintln!(
        "pressure trim: live heap {before} -> {after} bytes (released {})",
        before - after
    );
    assert!(before - after >= 2 * MIB);
    for (sheet, scroll_x) in parked {
        let view = &a.sheet_views[&sheet];
        assert_eq!(view.scroll_x, scroll_x);
        assert!(view.image_preview.image().is_none());
    }
    assert_eq!(a.workspace.editor().buffer.text().len_bytes(), cjk.len());
    let after_scene = scene(&mut a);
    let (before_text, after_text) = (format!("{before_scene:?}"), format!("{after_scene:?}"));
    if before_text != after_text {
        // Name the first difference: CI runners differ from dev Macs in installed fonts.
        let at = before_text
            .bytes()
            .zip(after_text.bytes())
            .position(|(b, a)| b != a)
            .unwrap_or(before_text.len().min(after_text.len()));
        let window = |text: &str| {
            let start = text.floor_char_boundary(at.saturating_sub(300));
            let end = text.ceil_char_boundary((at + 300).min(text.len()));
            text[start..end].to_owned()
        };
        panic!(
            "trim changed the scene at byte {at} of {}/{}:\nbefore: {}\nafter:  {}",
            before_text.len(),
            after_text.len(),
            window(&before_text),
            window(&after_text)
        );
    }
    assert!(
        render(&mut a, &after_scene) == before_pixels,
        "trim changed rendered pixels"
    );
}

fn pointer(a: &mut App, kind: MouseKind, position: Point) {
    a.handle_mouse_event(
        None,
        MouseEvent {
            button: 0,
            kind,
            position,
            click_count: 1,
            modifiers: Modifiers::default(),
            timestamp: 0.,
        },
    );
}

/// One floating drag of the middle tab: a diagonal sweep out of the strip and
/// back, released on the strip, then the landing runs to its end. Returns the
/// allocation calls made by the pointer moves alone.
fn tab_drag_cycle(a: &mut App, sheet: u64) -> usize {
    let _ = a.scene();
    let (_, rect) = *a.tab_hits.iter().find(|(id, _)| *id == sheet).unwrap();
    let start = Point {
        x: rect.x + rect.width / 2.,
        y: rect.y + rect.height / 2.,
    };
    pointer(a, MouseKind::Down, start);
    let _ = a.scene();
    pointer(
        a,
        MouseKind::Drag,
        Point {
            x: start.x + 6.,
            y: start.y + 3.,
        },
    );
    assert!(a.tab_press.as_ref().unwrap().drag.unwrap().floating);
    let before = allocation_calls();
    for step in 0..240 {
        let t = f64::from(step) / 239.;
        let (dx, dy) = if t < 0.5 {
            (300. * t * 2., 150. * t * 2.)
        } else {
            (300. - 420. * (t - 0.5) * 2., 150. * (1. - (t - 0.5) * 2.))
        };
        pointer(
            a,
            MouseKind::Drag,
            Point {
                x: start.x + dx,
                y: start.y + dy,
            },
        );
    }
    let moves = allocation_calls() - before;
    let end = Point {
        x: start.x - 120.,
        y: start.y,
    };
    pointer(a, MouseKind::Up, end);
    let far = Instant::now() + Duration::from_secs(1);
    a.advance_tab_landing(None, far);
    a.release_landed_tab_image(None, far + Duration::from_secs(1), true);
    assert!(a.tab_landing.is_none() && a.sessions.borrow().tab_drag.is_none());
    moves
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_floating_tab_moves_allocate_nothing_and_drags_return_to_baseline() {
    let mut a = app();
    named(&mut a, "new_file", json!({}));
    named(&mut a, "new_file", json!({}));
    a.window_frame = Some([600., 300., a.window_size.width, a.window_size.height]);
    let sheet = a.workspace.workbench.groups[0].sheets[1];
    tab_drag_cycle(&mut a, sheet);
    let base = settled(&mut a);
    for _ in 0..100 {
        assert_eq!(
            tab_drag_cycle(&mut a, sheet),
            0,
            "pointer moves of a floating tab must not allocate"
        );
    }
    let after = settled(&mut a);
    assert_flat("floating tab drags", base, after, MIB / 4);
}

/// Polls the window until `ready`; a 120 s hang guard, not a latency bound.
#[track_caller]
fn wait_until(a: &mut App, what: &str, ready: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        a.poll_workspace_model();
        a.panels.poll(&mut a.workspace, 0..0);
        a.sync_active_view();
        if ready(a) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: {} / {:?}",
            a.panels.message,
            a.workspace.messages
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Every project folder has an index that is neither loading nor scanning.
fn index_idle(a: &App) -> bool {
    a.panels.intel.projects.len() == a.workspace.folders.len() && !a.panels.intel.busy()
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_project_bundle_add_close_returns_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("Fixture.app");
    let resources = root.join("Contents/Resources");
    std::fs::create_dir_all(&resources).unwrap();
    for i in 0..300 {
        let (ext, content) = match i % 4 {
            0 => (
                "js",
                format!("export function bundleItem{i}(value) {{\n  return value?.name ?? 'alpha';\n}}\n"),
            ),
            1 => ("json", "{\n  \"name\": \"asset\",\n  \"ids\": [1, 2, 3]\n}\n".into()),
            2 => (
                "html",
                "<!doctype html>\n<style>.asset { display: none; }</style>\n<script>function page() { return 'asset'; }</script>\n<h1>Asset</h1>\n".into(),
            ),
            _ => ("css", ".asset:hover {\n  color: #123abc;\n  display: grid;\n}\n".into()),
        };
        std::fs::write(resources.join(format!("asset{i}.{ext}")), content).unwrap();
    }
    {
        let item = "\"alpha bravo charlie delta echo foxtrot golf hotel\",17,0,true,null,";
        let line = format!(
            "function minifiedBundleItem(){{return [{}0];}}",
            item.repeat(1_500_000 / item.len())
        );
        for i in 0..4 {
            std::fs::write(resources.join(format!("min{i}.js")), &line).unwrap();
        }
    }
    std::fs::write(resources.join("blob.bin"), vec![0; 512 * 1024]).unwrap();

    let mut a = app();
    a.trim_memory(memory::Trim::Pressure);
    let base = settled(&mut a);
    let mut first_close = None;
    for round in 1..=5 {
        reset_peak();
        named(&mut a, "add_folder", json!({"dir": root}));
        wait_until(&mut a, "bundle indexed", |a| {
            a.panels.intel.projects.len() == 1 && index_idle(a)
        });
        let index = &a.panels.intel.projects[0].index;
        let status = index.status();
        assert_eq!(status.indexed_files, 304, "{status:?}");
        assert_eq!(status.skipped_files, 1, "{status:?}");
        assert_eq!(status.skipped_symbols_minified, 4, "{status:?}");
        assert_eq!(index.lookup_definition("bundleItem0").len(), 1);
        assert!(index.lookup_definition("minifiedBundleItem").is_empty());
        assert_eq!(
            index
                .shared_index()
                .read()
                .unwrap()
                .word_count("minifiedBundleItem"),
            4
        );
        let peak = peak_bytes() - base;
        eprintln!(
            "bundle cycle {round}: peak +{:.2} MiB",
            peak as f64 / MIB as f64
        );
        // About twice the measured 12.5 MiB peak on macOS. Before streaming
        // and the words-only guard the same fixture peaked above 100 MiB.
        assert!(peak <= 26 * MIB, "bundle heap peak too high: {peak} bytes");

        named(&mut a, "close_folder_list", json!({}));
        wait_until(&mut a, "bundle closed", |a| {
            a.workspace.folders.is_empty() && index_idle(a)
        });
        settled(&mut a);
        a.trim_memory(memory::Trim::Pressure);
        let after = settled(&mut a);
        assert_flat("bundle closed under pressure", base, after, 3 * MIB);
        assert_flat(
            "bundle close growth",
            *first_close.get_or_insert(after),
            after,
            MIB,
        );
    }
}

/// A project directory with a `.sublime-project` and `files` Rust and Markdown files,
/// each with identifiers of its own.
fn write_project(root: &Path, name: &str, files: usize) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    for i in 0..files {
        std::fs::write(
            dir.join(format!("src/{name}_{i}.rs")),
            format!(
                "/// {name} item {i}\npub fn {name}_item_{i}(value: u32) -> u32 {{\n    let {name}_local_{i} = value * {i};\n    {name}_local_{i} + 1\n}}\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("README.md"),
        format!("# {name}\n\nSee `{name}_item_0` and `{name}_item_1`.\n"),
    )
    .unwrap();
    let project = dir.join(format!("{name}.sublime-project"));
    std::fs::write(&project, r#"{"folders": [{"path": "."}]}"#).unwrap();
    project
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_project_switches_return_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let projects: Vec<_> = ["alpha", "bravo", "charlie", "delta"]
        .iter()
        .map(|name| write_project(&root, name, 12))
        .collect();
    let mut a = app();
    let cycle = |a: &mut App| {
        for project in &projects {
            named(a, "open_project", json!({"file": project}));
            wait_until(a, "project index", index_idle);
            let folder = project.parent().unwrap();
            let name = folder.file_name().unwrap().to_str().unwrap();
            for i in 0..3 {
                named(
                    a,
                    "open_file",
                    json!({"file": folder.join(format!("src/{name}_{i}.rs"))}),
                );
            }
            let _ = a.scene();
            named(
                a,
                "show_overlay",
                json!({"overlay": "goto", "text": "@item"}),
            );
            let _ = a.scene();
            named(a, "hide_overlay", json!({}));
            let _ = settled(a);
        }
    };
    cycle(&mut a);
    let base = settled(&mut a);
    for _ in 0..4 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    // One project at a time: one index, one project workspace writer.
    assert_eq!(a.panels.intel.projects.len(), 1);
    assert!(a.sessions.borrow().project_writers() <= 1);
    assert_flat("project switches", base, after, MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_find_in_files_repeated_returns_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let project = write_project(&root, "search", 60);
    let mut a = app();
    named(&mut a, "open_project", json!({"file": project}));
    wait_until(&mut a, "project index", index_idle);
    let search = |a: &mut App, pattern: &str, use_buffer: bool| {
        named(
            a,
            "show_panel",
            json!({"panel": "find_in_files", "pattern": pattern, "use_buffer": use_buffer}),
        );
        named(a, "find_in_files_start", json!({}));
        wait_until(a, "find in files", |a| a.panels.file_complete);
        let _ = a.scene();
    };
    // Results in the Find Results buffer accumulate by design until it closes, so each
    // cycle searches twice, then closes the buffer.
    let buffer_cycle = |a: &mut App| {
        search(a, "search_local_", true);
        search(a, "value", true);
        named(a, "hide_panel", json!({}));
        assert!(a.workspace.tabs[a.workspace.active].find_results);
        discard(a);
    };
    buffer_cycle(&mut a);
    let base = settled(&mut a);
    for _ in 0..8 {
        buffer_cycle(&mut a);
    }
    let after = settled(&mut a);
    assert_flat("find in files, buffer closed", base, after, MIB);

    // Results shown in the panel replace the previous search.
    search(&mut a, "search_local_", false);
    named(&mut a, "hide_panel", json!({}));
    let base = settled(&mut a);
    for _ in 0..8 {
        search(&mut a, "search_local_", false);
        search(&mut a, "value", false);
        named(&mut a, "hide_panel", json!({}));
    }
    search(&mut a, "search_local_", false);
    named(&mut a, "hide_panel", json!({}));
    let after = settled(&mut a);
    assert_flat("find in files, panel", base, after, MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_project_files_added_and_deleted_return_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let project = write_project(&root, "churn", 8);
    let folder = project.parent().unwrap().to_path_buf();
    let mut a = app();
    named(&mut a, "open_project", json!({"file": project}));
    wait_until(&mut a, "project index", index_idle);
    let defined = |a: &App, name: &str| {
        a.panels.intel.projects[0]
            .index
            .lookup_definition(name)
            .len()
    };
    let mut round = 0;
    let mut cycle = |a: &mut App| {
        round += 1;
        let names: Vec<_> = (0..40).map(|i| format!("added_{round}_{i}")).collect();
        for name in &names {
            std::fs::write(
                folder.join(format!("src/{name}.rs")),
                format!("pub fn {name}_item() -> u32 {{ let {name}_local = 1; {name}_local }}\n"),
            )
            .unwrap();
        }
        let last = format!("{}_item", names[names.len() - 1]);
        wait_until(a, "added files indexed", |a| defined(a, &last) == 1);
        for name in &names {
            std::fs::remove_file(folder.join(format!("src/{name}.rs"))).unwrap();
        }
        wait_until(a, "deleted files dropped", |a| {
            names
                .iter()
                .all(|name| defined(a, &format!("{name}_item")) == 0)
        });
        wait_until(a, "project index", index_idle);
    };
    cycle(&mut a);
    let base = settled(&mut a);
    let storage = |a: &App| {
        a.panels.intel.projects[0]
            .index
            .shared_index()
            .read()
            .unwrap()
            .storage_bytes() as isize
    };
    let base_storage = storage(&a);
    for _ in 0..6 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    // Spellings of deleted files are compacted away once a quarter of the index is dead.
    let grown_storage = storage(&a) - base_storage;
    assert!(
        grown_storage < 256 * 1024,
        "index storage grew {grown_storage} bytes over the churn"
    );
    assert_flat("files added and deleted", base, after, MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_idle_regex_trims_and_recompiles_return_to_baseline() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = [
        "crates/velocity/src/cli.rs",
        "docs/behavior.md",
        "Cargo.toml",
        ".github/workflows/ci.yml",
        "scripts/e2e/run.sh",
        "scripts/bench-headless.py",
    ]
    .map(|name| repo.join(name));
    let mut a = app();
    let idle = |a: &mut App| {
        let _ = settled(a);
        // Two idle periods: caches first, then cheap machines.
        for _ in 0..3 {
            vel_syntax::trim_idle_regex_machines();
        }
    };
    let cycle = |a: &mut App| {
        for path in &files {
            named(a, "open_file", json!({"file": path}));
            let _ = settled(a);
        }
        named(a, "close_all", json!({}));
        idle(a);
    };
    cycle(&mut a);
    let base = settled(&mut a);
    let stats = a.workspace.assets.syntaxes.matcher_stats().unwrap();
    for _ in 0..5 {
        cycle(&mut a);
    }
    let after = settled(&mut a);
    let later = a.workspace.assets.syntaxes.matcher_stats().unwrap();
    // Every cycle really evicted and recompiled machines.
    assert!(later.idle_evictions > stats.idle_evictions);
    assert!(later.compilations > stats.compilations);
    assert_flat("idle regex trims", base, after, MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_single_line_json_close_does_not_allocate_in_the_background() {
    use std::io::{BufWriter, Write};
    const BYTES: usize = 8 * 1024 * 1024;
    const ITEM: &[u8] =
        br#"{"id":123456,"name":"alpha","tags":["x","y","z"],"value":3.14159,"ok":true}"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("min.json");
    {
        let mut out = BufWriter::new(std::fs::File::create(&path).unwrap());
        out.write_all(b"[").unwrap();
        for _ in 0..BYTES / (ITEM.len() + 1) {
            out.write_all(ITEM).unwrap();
            out.write_all(b",").unwrap();
        }
        out.write_all(b"null]").unwrap();
        out.flush().unwrap();
    }
    let bytes = std::fs::metadata(&path).unwrap().len() as isize;
    let mut a = app();
    let base = settled(&mut a);
    crate::alloc_count::reset_peak();
    named(&mut a, "open_file", json!({"file": path}));
    wait_until(&mut a, "single-line JSON open", |a| {
        let tab = &a.workspace.tabs[a.workspace.active];
        tab.path.as_ref() == Some(&path) && tab.loading.is_none()
    });
    named(&mut a, "move_to", json!({"to": "eof"}));
    let _ = a.scene();
    let editor = a.workspace.editor();
    assert_eq!(
        editor.buffer.view(editor.id).sel().primary().unwrap().b,
        bytes as usize
    );
    let before = settled(&mut a);
    let peak = crate::alloc_count::peak_bytes() - base;
    assert!(peak <= 12 * bytes + 64 * MIB, "JSON peak: {peak} bytes");

    discard(&mut a);
    let mut after_peak = isize::MIN;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        let live = live_bytes();
        after_peak = after_peak.max(live);
        assert!(
            live <= before + 16 * MIB,
            "JSON allocated {} bytes after close",
            live - before
        );
        a.poll_workspace_model();
        let _ = a.scene();
    }
    eprintln!(
        "single-line JSON: open/EOF peak {:+.1} MiB, largest post-close sample {:+.1} MiB over baseline",
        peak as f64 / MIB as f64,
        (after_peak - base) as f64 / MIB as f64,
    );
    assert_flat("single-line JSON close", base, settled(&mut a), MIB);
}

#[test]
fn long_line_worker_stops_when_app_closes_during_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("mid-repair.json");
    std::fs::write(&path, format!("[{}null]", r#"{"x":true},"#.repeat(50_000))).unwrap();
    let (entered, started) = std::sync::mpsc::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let (exited, stopped) = std::sync::mpsc::channel();
    let mut a = app();
    crate::language::PAUSE_NEXT_REPAIR.with(|slot| {
        slot.replace(Some(crate::language::RepairPause {
            entered,
            resume: paused,
            exited,
        }));
    });
    named(&mut a, "open_file", json!({"file": path}));
    wait_until(&mut a, "open repair fixture", |a| {
        let tab = &a.workspace.tabs[a.workspace.active];
        tab.path.as_ref() == Some(&path) && tab.loading.is_none()
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    discard(&mut a);
    assert!(a.workspace.empty);
    resume.send(()).unwrap();
    // A generous timeout is a scheduler hang guard; the asserted bool comes
    // from the in-progress repair bailing out at its paused token checkpoint.
    assert!(stopped.recv_timeout(Duration::from_secs(2)).unwrap());
}

fn write_word_fixture(path: &Path, bytes: usize) {
    use std::io::Write as _;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut left = bytes;
    let mut line = Vec::new();
    for i in 0.. {
        line.clear();
        for word in i * 10..i * 10 + 10 {
            write!(line, "w{word:05x} ").unwrap();
        }
        line.push(b'\n');
        let n = left.min(line.len());
        out.write_all(&line[..n]).unwrap();
        left -= n;
        if left == 0 {
            break;
        }
    }
    out.flush().unwrap();
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_large_edit_keeps_one_word_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("words.txt");
    write_word_fixture(&path, 8 * MIB as usize);
    let mut a = app();
    let base = settled(&mut a);
    reset_peak();
    named(&mut a, "open_file", json!({"file": path}));
    let await_analysis = |a: &mut App| {
        wait_until(a, "word index", |a| {
            a.workspace
                .editor()
                .language
                .borrow()
                .as_ref()
                .is_some_and(|l| l.analysis.is_some())
        });
    };
    await_analysis(&mut a);
    let source = a
        .workspace
        .editor()
        .language
        .borrow()
        .as_ref()
        .unwrap()
        .words
        .clone();
    for edit in 0..10 {
        if edit == 9 {
            let editor = a.workspace.editor_mut();
            editor.set_selection(Selection::from_regions(
                (0..1000).map(|i| Region::caret(editor.text.line_to_byte(i * 100))),
            ));
        }
        a.handle_text_input(
            None,
            TextInput::Insert {
                text: "x".into(),
                replacement: None,
            },
        );
        let _ = a.scene();
        await_analysis(&mut a);
        let language = a.workspace.editor().language.borrow();
        let language = language.as_ref().unwrap();
        let analysis = language.analysis.as_ref().unwrap();
        assert_eq!(analysis.version, a.workspace.editor().buffer.change_id());
        assert!(Arc::ptr_eq(&source, &analysis.words));
        assert!(source.estimated_storage_bytes() < 4 * MIB as usize);
    }
    assert_flat("large edit settled", base, settled(&mut a), 96 * MIB);
    assert_flat("large edit peak", base, peak_bytes(), 128 * MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_200_small_tabs_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = app();
    let base = settled(&mut a);
    for i in 0..200 {
        let path = dir.path().join(format!("doc{i}.rs"));
        std::fs::write(
            &path,
            format!("fn item_{i}() {{ let value_{i} = {i}; }}\n").repeat(200),
        )
        .unwrap();
        named(&mut a, "open_file", json!({"file": path}));
    }
    assert_eq!(a.workspace.tabs.len(), 200);
    wait_until(&mut a, "small tab analyses", |a| {
        a.workspace.tabs.iter().all(|t| {
            t.editor
                .language
                .borrow()
                .as_ref()
                .is_some_and(|l| l.ready())
        })
    });
    assert_flat("200 small tabs", base, settled(&mut a), 200 * 265 * 1024);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_truncated_output_retained_budget() {
    let mut a = app();
    let base = settled(&mut a);
    a.panels.configure_output(&a.workspace, None, true);
    a.panels.panel = Some(crate::panels::Panel::Output);
    let chunk = "build output line with some words error: file.rs:12:3 warning\n".repeat(1600);
    for _ in 0..(20 * MIB as usize).div_ceil(chunk.len()) {
        a.builds.append_stdout_for_test(&mut a.panels, &chunk);
        a.panels.poll(&mut a.workspace, 0..0);
        let _ = a.scene();
    }
    assert!(a.panels.output.starts_with("[output truncated]"));
    named(&mut a, "hide_panel", json!({}));
    a.trim_memory(super::memory::Trim::Pressure);
    assert_flat("truncated output", base, settled(&mut a), 32 * MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_wrapped_four_megabyte_line_peak() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("line.txt");
    let line = "abcd ef ".repeat(MIB as usize / 2);
    std::fs::write(&path, line).unwrap();
    let mut a = app();
    let base = settled(&mut a);
    reset_peak();
    named(&mut a, "open_file", json!({"file": path}));
    let _ = a.scene();
    assert!(a.workspace.editor().layout.borrow().wrapped());
    assert_flat("wrapped long line peak", base, peak_bytes(), 16 * MIB);
}

#[test]
#[ignore = "memory soak: run alone with --ignored --test-threads=1"]
fn memory_soak_close_during_word_analysis_recovers_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mid-analysis.txt");
    // Stay below the 32 MiB default `large_file.indexing_bytes` threshold so
    // background word analysis actually starts for this large document.
    write_word_fixture(&path, 24 * MIB as usize);
    let mut a = app();
    let base = settled(&mut a);
    let (entered, started) = std::sync::mpsc::channel();
    crate::language::PAUSE_NEXT_WORD_INDEX.with(|slot| slot.replace(Some(entered)));
    named(&mut a, "open_file", json!({"file": path}));
    started
        .recv_timeout(crate::test_timing::HANG_GUARD)
        .unwrap();
    let close = Instant::now();
    discard(&mut a);
    let before = live_bytes() - base;
    while live_bytes() > base + 4 * MIB && close.elapsed() < Duration::from_secs(2) {
        a.poll_workspace_model();
        a.panels.poll(&mut a.workspace, 0..0);
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!(
        "close mid-analysis: immediate {:+.1} MiB; recovery {:?}",
        before as f64 / MIB as f64,
        close.elapsed()
    );
    assert_flat("close mid-analysis", base, live_bytes(), 4 * MIB);
}
