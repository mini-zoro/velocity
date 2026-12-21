//! Memory probes: print where the heap goes in a replayed session. Not assertions and
//! not part of the soak run (`memory_soak`); run one at a time:
//! `cargo test --release -p velocity --bin velocity -- --ignored --nocapture memory_probe_`.
use super::memory_soak_tests::{MIB, app, discard, named, settled};
use super::*;
use vel_text::Text;

/// The twelve files the GUI memory gate (`scripts/e2e/memory.swift`) copies into its project.
const GATE_FILES: [&str; 12] = [
    "crates/vel-render/src/gpu.rs",
    "crates/vel-render/src/font.rs",
    "crates/velocity/src/cli.rs",
    "crates/vel-render/src/atlas.rs",
    "crates/vel-platform/src/memory_guard.rs",
    "docs/behavior.md",
    "Cargo.toml",
    ".github/workflows/ci.yml",
    "scripts/e2e/run.sh",
    "scripts/bench-headless.py",
    "scripts/e2e/ax-support.swift",
    "crates/vel-render/src/quads.wgsl",
];

#[cfg(target_os = "macos")]
fn malloc_zone_bytes() -> (usize, usize) {
    #[derive(Default)]
    #[repr(C)]
    struct Statistics {
        blocks_in_use: u32,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }
    unsafe extern "C" {
        fn malloc_zone_statistics(zone: *mut std::ffi::c_void, stats: *mut Statistics);
    }
    let mut stats = Statistics::default();
    // SAFETY: NULL asks for all zones; the struct has malloc_statistics_t's layout.
    unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut stats) };
    (stats.size_in_use, stats.size_allocated)
}
#[cfg(not(target_os = "macos"))]
fn malloc_zone_bytes() -> (usize, usize) {
    (0, 0)
}

fn probe_line(label: &str, a: &mut App) -> isize {
    let live = settled(a);
    let (in_use, allocated) = malloc_zone_bytes();
    let footprint = vel_platform::metrics::phys_footprint_bytes().unwrap_or(0);
    let syntaxes = &a.workspace.assets.syntaxes;
    let regex = syntaxes.matcher_stats().unwrap_or_default();
    eprintln!(
        "probe {label:<28} live {:7.2} MiB  malloc in-use {:7.2} reserved {:7.2}  footprint {:7.2}  machines {:6.2} MiB ({} sets, {} compiles, {} evictions, {} idle releases, {} idle evictions)",
        live as f64 / MIB as f64,
        in_use as f64 / MIB as f64,
        allocated as f64 / MIB as f64,
        footprint as f64 / MIB as f64,
        regex.resident_bytes as f64 / MIB as f64,
        regex.pattern_sets,
        regex.compilations,
        regex.evictions,
        regex.idle_cache_releases,
        regex.idle_evictions,
    );
    live
}

/// Compare the settled heap with the same ten tabs and 300 small project files.
/// CSS is indexed but not opened, so the probe also exercises index-only grammars.
#[test]
#[ignore = "memory probe: run alone with --ignored --nocapture"]
fn memory_probe_index_and_tabs_steady_state() {
    const FILES: [(&str, &str); 5] = [
        (
            "rs",
            "/// Find the next item.\npub fn item_{n}(values: &[u32]) -> Option<u32> {\n    values.iter().find(|&&v| v > {n}).copied()\n}\n",
        ),
        (
            "js",
            "// Map records to a stable key.\nexport function item_{n}(records) {\n  return records.map(({ name }) => name.replace(/\\W+/g, '-'));\n}\n",
        ),
        (
            "json",
            "{\n  \"name\": \"item_{n}\",\n  \"value\": {n},\n  \"flags\": [true, null, {\"description\": \"fixture\"}]\n}\n",
        ),
        (
            "md",
            "## Item {n}\n\nRead the [guide](https://example.com/guide) for **details**.\n\n```js\nconst record = { id: {n} };\n```\n",
        ),
        (
            "css",
            ".item-{n}:hover > .icon {\n  color: var(--foreground, #abc);\n  transform: translateX(2px);\n}\n",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let files: Vec<_> = (0..300)
        .map(|i| {
            let (ext, text) = FILES[i % FILES.len()];
            let path = root.join(format!("item_{i:03}.{ext}"));
            let text = text.replace("{n}", &i.to_string());
            std::fs::write(&path, text).unwrap();
            path
        })
        .collect();
    let mut a = app();
    vel_platform::memory_pressure::enable();
    vel_syntax::enable_syntax_idle_trim(
        Duration::from_secs(5),
        vel_platform::memory_pressure::request,
    );
    for (i, path) in files
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 5 != 4)
        .take(10)
    {
        named(&mut a, "open_file", json!({"file": path}));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            a.poll_workspace_model();
            a.sync_active_view();
            let _ = a.scene();
            let tab = a
                .workspace
                .tabs
                .iter()
                .find(|t| t.path.as_ref() == Some(path));
            if tab.is_some_and(|t| {
                t.editor
                    .language
                    .borrow()
                    .as_ref()
                    .is_some_and(|l| l.highlight_complete())
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "tab {i} did not finish highlighting"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    probe_line("ten tabs before indexing", &mut a);
    a.panels.add_folder(&mut a.workspace, root.clone()).unwrap();
    let start = Instant::now();
    loop {
        a.poll_workspace_model();
        a.panels.poll(&mut a.workspace, 0..0);
        if a.panels.intel.projects.first().is_some_and(|p| {
            let status = p.index.status();
            !status.active
                && status.pending_files == 0
                && status.total_files == files.len()
                && status.indexed_files + status.cached_files >= files.len()
        }) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "index did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let indexed = Instant::now();
    eprintln!(
        "probe indexed {} files in {:.2} s",
        files.len(),
        start.elapsed().as_secs_f64()
    );
    for (seconds, label) in [
        (0, "indexed"),
        (6, "idle 6 s"),
        (20, "idle 20 s"),
        (65, "idle 65 s"),
    ] {
        std::thread::sleep(Duration::from_secs(seconds).saturating_sub(indexed.elapsed()));
        probe_line(label, &mut a);
    }
}

/// Replays the GUI memory gate's one-window session without a window and prints the
/// heap after each step. Not an assertion: `cargo test --release -p velocity --bin
/// velocity -- --ignored --nocapture memory_probe_gate_session`.
#[test]
#[ignore = "memory probe: run alone with --ignored --nocapture"]
fn memory_probe_gate_session() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let files: Vec<PathBuf> = GATE_FILES
        .iter()
        .map(|name| {
            let target = root.join(name);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(repo.join(name), &target).unwrap();
            target
        })
        .collect();
    let _ = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status();
    let mut a = app();
    probe_line("app", &mut a);
    if std::env::var_os("PROBE_TRACK").is_some() {
        crate::alloc_count::sites::TRACK.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if std::env::var_os("PROBE_ANALYZE_FIRST").is_some() {
        // Parser caches alone: the same analysis the index runs, results dropped.
        let assets = a.workspace.assets.clone();
        for path in &files {
            let source = std::fs::read_to_string(path).unwrap();
            drop(vel_index::analyze(
                path,
                &source,
                &assets.syntaxes,
                &assets.metadata,
            ));
        }
        probe_line("files analyzed, dropped", &mut a);
    }
    a.panels.add_folder(&mut a.workspace, root.clone()).unwrap();
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        a.workspace.poll();
        a.panels.poll(&mut a.workspace, 0..100);
        if a.panels
            .intel
            .projects
            .first()
            .is_some_and(|p| !p.index.status().active)
        {
            break;
        }
        assert!(Instant::now() < until, "index did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    probe_line("project indexed", &mut a);
    {
        let index = a.panels.intel.projects[0].index.shared_index();
        let index = index.read().unwrap();
        eprintln!(
            "probe index storage {:.2} MiB, {} symbols",
            index.storage_bytes() as f64 / MIB as f64,
            index.symbol_count()
        );
    }
    for path in &files[..10] {
        named(&mut a, "open_file", json!({"file": path}));
        let _ = settled(&mut a);
    }
    probe_line("ten tabs", &mut a);
    let edit = |a: &mut App, intensity: usize| {
        named(a, "move_to", json!({"to": "bof"}));
        for _ in 0..4 * intensity {
            named(a, "move", json!({"by": "pages", "forward": true}));
            let _ = a.scene();
        }
        named(a, "move_to", json!({"to": "eof"}));
        let _ = a.scene();
        named(a, "move_to", json!({"to": "bof"}));
        for i in 0..3 * intensity {
            named(
                a,
                "insert",
                json!({"characters": format!("// memory gate line {i}: the quick brown fox\n")}),
            );
            let _ = a.scene();
        }
        named(a, "move", json!({"by": "lines", "forward": true}));
        named(a, "find_under_expand", json!({}));
        named(a, "find_under_expand", json!({}));
        named(a, "single_selection", json!({}));
        named(a, "show_panel", json!({"panel": "find"}));
        named(a, "find_next", json!({}));
        named(a, "find_next", json!({}));
        named(a, "hide_panel", json!({}));
        named(
            a,
            "show_overlay",
            json!({"overlay": "goto", "show_files": true}),
        );
        let _ = a.scene();
        named(a, "hide_overlay", json!({}));
        named(a, "save", json!({}));
        let _ = settled(a);
    };
    edit(&mut a, 3);
    probe_line("edited", &mut a);
    for _ in 0..12 {
        named(&mut a, "next_view", json!({}));
        let _ = settled(&mut a);
    }
    for _ in 0..6 {
        named(&mut a, "prev_view", json!({}));
        let _ = settled(&mut a);
    }
    edit(&mut a, 1);
    probe_line("tabs cycled, edited", &mut a);
    named(&mut a, "select_by_index", json!({"index": 0}));
    for _ in 0..5 {
        named(&mut a, "close", json!({}));
    }
    probe_line("five tabs closed", &mut a);
    if std::env::var_os("PROBE_TIMING").is_some() {
        probe_highlight_timing(&a.workspace.assets.clone(), &repo);
    }
    for pass in 1..=3 {
        let trim = vel_syntax::trim_idle_regex_machines();
        eprintln!("probe idle trim {pass}: {trim:?}");
        probe_line(&format!("idle regex trim {pass}"), &mut a);
    }
    let released = vel_platform::memory_pressure::measure_relief().unwrap();
    eprintln!(
        "probe allocator relief reported {:.2} MiB",
        released as f64 / MIB as f64
    );
    probe_line("after allocator relief", &mut a);
    if std::env::var_os("PROBE_TRACK").is_some() {
        crate::alloc_count::sites::report(12, 30);
    }
    if let Some(seconds) = std::env::var("PROBE_PAUSE")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        eprintln!("PROBE_PAUSE {}", std::process::id());
        // macOS 26 returns freed pages through deferred reclamation, about a minute later.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            std::thread::sleep(Duration::from_secs(15));
            eprintln!(
                "probe after {:3.0} s idle: footprint {:.2} MiB",
                start.elapsed().as_secs_f64(),
                vel_platform::metrics::phys_footprint_bytes().unwrap_or(0) as f64 / MIB as f64
            );
        }
    }
}

/// Viewport (first 60 lines) and whole-file highlight times with warm machines, after the
/// search caches were released, and after every machine was evicted.
fn probe_highlight_timing(assets: &crate::language::Assets, repo: &Path) {
    let scheme = Arc::new(vel_color_scheme::ColorScheme::velocity_dark());
    let files = [
        "crates/velocity/src/app.rs",
        "crates/velocity/src/panels.rs",
        "docs/performance.md",
        "scripts/bench-headless.py",
        "scripts/package-macos.sh",
        ".github/workflows/gui-e2e.yml",
    ];
    let run = |label: &str, prepare: &dyn Fn()| {
        for name in files {
            let path = repo.join(name);
            let text = Text::from(std::fs::read_to_string(&path).unwrap().as_str());
            let syntax = assets
                .syntaxes
                .find_syntax_for_file(&path)
                .unwrap()
                .unwrap();
            prepare();
            let compiles = assets
                .syntaxes
                .matcher_stats()
                .unwrap_or_default()
                .compilations;
            let at = Instant::now();
            let mut engine = vel_highlight::DocumentHighlighter::new(
                text.clone(),
                vel_buffer::ChangeId(0),
                assets.syntaxes.clone(),
                syntax,
                scheme.clone(),
            );
            let _ = engine.request_lines(vel_buffer::ChangeId(0), 0..60, Duration::from_secs(30));
            let viewport = at.elapsed();
            let viewport_compiles = assets
                .syntaxes
                .matcher_stats()
                .unwrap_or_default()
                .compilations
                - compiles;
            engine.finish().unwrap();
            let whole = at.elapsed();
            let stats = assets.syntaxes.matcher_stats().unwrap_or_default();
            eprintln!(
                "probe timing {label:<16} {name:<34} viewport {:7.2} ms ({viewport_compiles} compiles)  file {:8.2} ms ({} compiles, {} lines)",
                viewport.as_secs_f64() * 1000.,
                whole.as_secs_f64() * 1000.,
                stats.compilations - compiles,
                text.len_lines(),
            );
        }
    };
    run("first", &|| {});
    run("warm", &|| {});
    // An idle pass releases what was unused since the previous one; cheap machines
    // go on the pass after that.
    run("caches released", &|| {
        vel_syntax::trim_idle_regex_machines();
        vel_syntax::trim_idle_regex_machines();
    });
    run("evicted", &|| {
        for _ in 0..3 {
            vel_syntax::trim_idle_regex_machines();
        }
    });
    let stats = assets.syntaxes.matcher_stats().unwrap_or_default();
    let mut ms = stats.compile_ms.clone();
    ms.sort_by(f64::total_cmp);
    let pick = |q: f64| {
        ms.get(((ms.len() as f64 - 1.) * q) as usize)
            .copied()
            .unwrap_or(0.)
    };
    eprintln!(
        "probe compile ms: n {} sum {:.1} p50 {:.3} p90 {:.3} p99 {:.3} max {:.3}",
        ms.len(),
        ms.iter().sum::<f64>(),
        pick(0.5),
        pick(0.9),
        pick(0.99),
        pick(1.)
    );
}

#[test]
#[ignore = "probe"]
fn memory_probe_many_open_tabs_per_cycle() {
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
    let mut last = settled(&mut a);
    let track = std::env::var("PROBE_TRACK_FROM")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(usize::MAX);
    let cycles = std::env::var("PROBE_CYCLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    for i in 0..cycles {
        if i == track {
            crate::alloc_count::sites::TRACK.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        cycle(&mut a);
        let now = settled(&mut a);
        eprintln!(
            "cycle {i:2}: live {:.3} MiB ({:+.3})  sheet_views {} recent {} closed {}",
            now as f64 / MIB as f64,
            (now - last) as f64 / MIB as f64,
            a.sheet_views.len(),
            a.workspace.recent_files.len(),
            a.workspace.closed_files.len(),
        );
        last = now;
    }
    if std::env::var_os("PROBE_LONG_SETTLE").is_some() {
        std::thread::sleep(Duration::from_secs(3));
        let now = settled(&mut a);
        eprintln!(
            "after 3 s more: live {:.3} MiB ({:+.3})",
            now as f64 / MIB as f64,
            (now - last) as f64 / MIB as f64
        );
    }
    if std::env::var_os("PROBE_FRAMES").is_some() {
        for _ in 0..400 {
            let _ = a.scene();
        }
        let now = settled(&mut a);
        eprintln!(
            "after 400 frames: live {:.3} MiB ({:+.3})",
            now as f64 / MIB as f64,
            (now - last) as f64 / MIB as f64
        );
    }
    if track != usize::MAX {
        crate::alloc_count::sites::report(14, 25);
    }
}

#[test]
#[ignore = "memory probe: run alone with --ignored --nocapture"]
fn memory_probe_idle_trim_cycles() {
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
    let trims = std::env::var_os("PROBE_NO_TRIM").is_none();
    let track = std::env::var("PROBE_TRACK_FROM")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(usize::MAX);
    let mut a = app();
    let mut last = settled(&mut a);
    for i in 0..10 {
        if i == track {
            crate::alloc_count::sites::TRACK.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        for path in &files {
            named(&mut a, "open_file", json!({"file": path}));
            let _ = settled(&mut a);
        }
        named(&mut a, "close_all", json!({}));
        let _ = settled(&mut a);
        if trims {
            for _ in 0..3 {
                vel_syntax::trim_idle_regex_machines();
            }
        }
        let now = settled(&mut a);
        let stats = a.workspace.assets.syntaxes.matcher_stats().unwrap();
        eprintln!(
            "cycle {i}: live {:.3} MiB ({:+.3}) compiles {} idle evictions {} sets {}",
            now as f64 / MIB as f64,
            (now - last) as f64 / MIB as f64,
            stats.compilations,
            stats.idle_evictions,
            stats.pattern_sets
        );
        last = now;
    }
    if track != usize::MAX {
        crate::alloc_count::sites::report(14, 20);
    }
}

/// Heap held by the shared GPU device and one offscreen renderer.
#[test]
#[ignore = "memory probe: run alone with --ignored --nocapture"]
fn memory_probe_gpu_device() {
    let before = crate::alloc_count::live_bytes();
    let (in_use, _) = malloc_zone_bytes();
    let footprint = vel_platform::metrics::phys_footprint_bytes().unwrap_or(0);
    let renderer = Renderer::offscreen(64, 64);
    std::thread::sleep(Duration::from_millis(200));
    let after = crate::alloc_count::live_bytes();
    let (in_use_after, _) = malloc_zone_bytes();
    let footprint_after = vel_platform::metrics::phys_footprint_bytes().unwrap_or(0);
    eprintln!(
        "probe gpu device + offscreen renderer: Rust heap {:+.2} MiB, all malloc zones {:+.2} MiB, footprint {:+.2} MiB ({})",
        (after - before) as f64 / MIB as f64,
        (in_use_after as f64 - in_use as f64) / MIB as f64,
        (footprint_after as f64 - footprint as f64) / MIB as f64,
        if renderer.is_ok() {
            "created"
        } else {
            "no adapter"
        }
    );
}

/// Local probe: peak and settled heap for large files of different shapes.
/// PROBE_MB (default 100) sets the size; PROBE_SHAPES filters (log,json,csv,short,bin).
/// Run each shape in a fresh test process so background work cannot contaminate another sample.
#[test]
#[ignore = "memory probe: run alone"]
fn memory_probe_large_files() {
    use std::io::Write;
    let mb: usize = std::env::var("PROBE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let only = std::env::var("PROBE_SHAPES").unwrap_or_default();
    let dir = tempfile::tempdir().unwrap();
    let size = mb * 1024 * 1024;
    let write = |name: &str, f: &dyn Fn(&mut std::io::BufWriter<std::fs::File>) -> usize| {
        let p = dir.path().join(name);
        let mut w = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
        let mut n = 0;
        while n < size {
            n += f(&mut w);
        }
        w.flush().unwrap();
        p
    };
    let mut shapes: Vec<(&str, std::path::PathBuf)> = Vec::new();
    let want = |s: &str| only.is_empty() || only.split(',').any(|x| x == s);
    if want("log") {
        shapes.push(("log", write("app.log", &|w| { let l = b"2026-11-30T12:00:00.123Z INFO  worker[42] request id=7f3a9c handled in 12 ms path=/api/v1/items?page=3\n"; w.write_all(l).unwrap(); l.len() })));
    }
    if want("json") {
        shapes.push(("json", write("min.json", &|w| { let l = br#"{"id":123456,"name":"alpha","tags":["x","y","z"],"value":3.14159,"ok":true},"#; w.write_all(l).unwrap(); l.len() })));
    }
    if want("csv") {
        shapes.push((
            "csv",
            write("data.csv", &|w| {
                let l = b"123456,alpha,bravo,charlie,3.14159,2026-11-30,true,42\n";
                w.write_all(l).unwrap();
                l.len()
            }),
        ));
    }
    if want("short") {
        shapes.push((
            "short",
            write("short.txt", &|w| {
                let l = b"abc\n";
                w.write_all(l).unwrap();
                l.len()
            }),
        ));
    }
    if want("bin") {
        shapes.push((
            "bin",
            write("blob.bin", &|w| {
                let mut b = [0u8; 4096];
                for (i, x) in b.iter_mut().enumerate() {
                    *x = (i * 131 % 251) as u8;
                }
                w.write_all(&b).unwrap();
                b.len()
            }),
        ));
    }
    for (shape, path) in shapes {
        let mut a = app();
        let base = settled(&mut a);
        crate::alloc_count::reset_peak();
        let sites = std::env::var("PROBE_SITES").is_ok();
        if sites {
            crate::alloc_count::sites::TRACK.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let started = Instant::now();
        named(&mut a, "open_file", json!({"file": path}));
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline
            && a.workspace
                .tabs
                .iter()
                .any(|t| t.loading.is_some() || t.binary_loading.is_some())
        {
            a.poll_workspace_model();
            let _ = a.scene();
            std::thread::sleep(Duration::from_millis(20));
        }
        let loaded_in = started.elapsed();
        let opened = settled(&mut a);
        let peak_open = crate::alloc_count::peak_bytes();
        named(&mut a, "move_to", json!({"to": "eof"}));
        let _ = a.scene();
        let at_end = settled(&mut a);
        let peak_end = crate::alloc_count::peak_bytes();
        let after_close = std::env::var("PROBE_AFTER_CLOSE").is_ok();
        if after_close {
            crate::alloc_count::sites::TRACK.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        discard(&mut a);
        if after_close {
            let mut reported = false;
            for i in 0..12 {
                std::thread::sleep(Duration::from_secs(2));
                if !reported && crate::alloc_count::live_bytes() - base > 300 * MIB {
                    reported = true;
                    eprintln!(
                        "BURST live +{:.0} MiB",
                        (crate::alloc_count::live_bytes() - base) as f64 / MIB as f64
                    );
                    crate::alloc_count::sites::report(22, 5);
                }
                a.poll_workspace_model();
                let _ = a.scene();
                eprintln!(
                    "AFTER close +{}s: live +{:.0} MiB",
                    2 * (i + 1),
                    (crate::alloc_count::live_bytes() - base) as f64 / MIB as f64
                );
            }
            crate::alloc_count::sites::report(18, 5);
        }
        let closed = settled(&mut a);
        if sites {
            crate::alloc_count::sites::report(16, 6);
        }
        let m = |v: isize| (v - base) as f64 / MIB as f64;
        eprintln!(
            "PROBE {shape} {mb} MiB file: loaded {:.1}s; peak +{:.0} MiB ({:.1}x); open +{:.0}; at eof +{:.0} (peak +{:.0}); closed +{:.1} MiB",
            loaded_in.as_secs_f64(),
            m(peak_open),
            m(peak_open) / mb as f64,
            m(opened),
            m(at_end),
            m(peak_end),
            m(closed)
        );
    }
}
