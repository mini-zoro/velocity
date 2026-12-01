//! Build selection, dispatch and output-panel commands.
use super::*;
use crate::cli::FileLocation;
use vel_text::Text;
pub(super) fn app(text: &str, profile: Option<&Path>) -> App {
    let options = Options::default();
    let workspace = Workspace::new(
        Text::from(text),
        profile.map(Path::to_path_buf),
        None,
        false,
    )
    .unwrap();
    let mut app = App::new(
        options.clone(),
        Clock::new(Instant::now(), std::time::SystemTime::now()),
        Reporter::for_options(&options, Instant::now()).unwrap(),
        workspace,
        Arc::new(AtomicBool::new(false)),
        std::rc::Rc::new(std::cell::RefCell::new(crate::session::Sessions::new(
            profile,
        ))),
    );
    app.panels.side_visible = false;
    app.sync_active_view();
    app.content = app.panels.layout(app.window_size);
    app.view.size = Size {
        width: app.content.width,
        height: app.content.height,
    };
    app.view.scene(app.workspace.editor());
    app
}
pub(super) fn named(a: &mut App, name: &str, args: Value) {
    a.run_named(None, name, &args);
}
pub(super) fn set(a: &mut App, name: &str, value: Value) {
    named(a, "set_setting", json!({"setting":name,"value":value}));
}
pub(super) fn key(a: &mut App, name: &str) -> bool {
    let viewport = a.viewport();
    a.dispatch_key_binding(
        None,
        &vel_config::keymap::Key::parse(name).unwrap(),
        Instant::now(),
        viewport,
    )
}
pub(super) fn finish(a: &mut App) {
    // This waits for process output and EOF, not launch performance. A cold
    // build can spend two seconds on login capture before exec is scheduled.
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.builds.task.is_some() {
        a.builds.poll(&mut a.panels);
        assert!(Instant::now() < deadline, "build timeout");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn build_dispatch_panel_save_all_restart_cancel_and_key_context() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("source");
    std::fs::write(&path, "old").unwrap();
    let mut a = app("", None);
    a.workspace
        .open(FileLocation {
            path: path.clone(),
            line: 1,
            column: 1,
        })
        .unwrap();
    a.sync_active_view();
    named(&mut a, "insert", json!({"characters":"new"}));
    set(&mut a, "show_panel_on_build", json!(false));
    named(&mut a, "build", json!({"cmd":["/bin/cat","$file"]}));
    finish(&mut a);
    assert_eq!(a.panels.panel, None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "newold");
    assert!(a.panels.output.starts_with("newold"));
    assert!(a.panels.output.contains("[Finished in "));
    assert!(!a.panels.output.contains("[dir:"));
    set(&mut a, "save_all_on_build", json!(false));
    named(&mut a, "insert", json!({"characters":"x"}));
    set(&mut a, "show_panel_on_build", json!(true));
    named(
        &mut a,
        "exec",
        json!({"cmd":["/bin/cat","$file"],"quiet":true}),
    );
    finish(&mut a);
    assert_eq!(a.panels.panel, Some(crate::panels::Panel::Output));
    assert_eq!(a.panels.output, "newold");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "newold");
    named(&mut a, "exec", json!({"cmd":["/bin/sleep","30"]}));
    assert!(key(&mut a, "ctrl+c"));
    finish(&mut a);
    assert!(a.panels.output.contains("[Cancelled]"));
    assert!(
        !key(&mut a, "ctrl+c"),
        "cancel binding must release Ctrl+C after completion"
    );
    named(&mut a, "exec", json!({"cmd":["/bin/sleep","30"]}));
    named(&mut a, "exec", json!({"cmd":["/bin/echo","replacement"]}));
    finish(&mut a);
    assert!(a.panels.output.starts_with("replacement\n"));
    a.workspace.build_systems =
        vec![vel_build::BuildSystem::parse("fixture", r#"{"cmd":["/bin/echo","f7"]}"#).unwrap()]
            .into();
    a.workspace.build_system = Some("fixture".into());
    assert!(key(&mut a, "f7"));
    finish(&mut a);
    assert!(a.panels.output.starts_with("f7\n"));
    named(&mut a, "new_build_system", json!({}));
    assert!(a.workspace.tabs[a.workspace.active].path.is_none());
    assert_eq!(
        a.workspace.tabs[a.workspace.active].name(),
        "untitled.sublime-build"
    );
    assert!(a.workspace.editor().text.to_string().contains("shell_cmd"));
}
#[test]
fn build_with_choices_filter_and_remember_variants() {
    let mut a = app("fn main() {}", None);
    a.workspace
        .set_file_type("Packages/Rust/Rust.sublime-syntax")
        .unwrap();
    a.workspace.build_systems=vec![
        vel_build::BuildSystem::parse("A",r#"{"selector":"source.rust","cmd":["/bin/echo","A"],"variants":[{"name":"Run","cmd":["/bin/echo","run"]}]}"#).unwrap(),
        vel_build::BuildSystem::parse("B",r#"{"selector":"source.rust - comment","cmd":["/bin/echo","B"]}"#).unwrap(),
        vel_build::BuildSystem::parse("No",r#"{"selector":"source.python","cmd":["false"]}"#).unwrap(),
    ].into();
    let choices = crate::build::Builds::choices(&a.workspace, true);
    assert_eq!(choices.len(), 3);
    assert!(!choices.iter().any(|c| c.caption == "No"));
    named(&mut a, "build", json!({}));
    assert!(a.builds.task.is_none());
    assert!(a.panels.overlay.is_some());
    let _ = key(&mut a, "escape");
    named(&mut a, "build", json!({"select":true}));
    a.panels.quick_input.set("Run");
    let viewport = a.viewport();
    a.panels.edited(&mut a.workspace, viewport);
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.panels.quick.items.is_empty() {
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(key(&mut a, "enter"));
    finish(&mut a);
    assert!(a.panels.output.starts_with("run\n"));
    named(&mut a, "build", json!({}));
    finish(&mut a);
    assert!(a.panels.output.starts_with("run\n"));
    named(&mut a, "set_build_system", json!({"name":"Automatic"}));
    assert!(a.builds.choice.is_none());
}
#[test]
fn build_output_format_table() {
    for (code, cancel, quiet, expected) in [
        (Some(0), false, false, "\n[Finished in 300ms]\n"),
        (
            Some(7),
            false,
            false,
            "\n[Finished in 300ms with exit code 7]\n",
        ),
        (None, true, false, "\n[Cancelled]\n"),
        (Some(0), false, true, ""),
        (Some(1), false, true, ""),
        (None, true, true, "\n[Cancelled]\n"),
    ] {
        assert_eq!(
            crate::build::finish_line(code, cancel, Duration::from_millis(300), quiet),
            expected
        );
    }
}

#[cfg(unix)]
#[test]
fn build_panel_sends_echoes_and_closes_stdin() {
    let mut a = app("editor contents", None);
    named(
        &mut a,
        "exec",
        json!({
            "shell_cmd": "printf 'name? '; /usr/bin/sed 's/^/received /'; printf 'saw EOF\\nerror.rs:2: actual\\n'",
            "interactive":true, "file_regex": "^((?:error|fake)\\.rs):(\\d+): (.*)$"
        }),
    );
    a.scene();
    let input = a.panels.input().expect("focused build input");
    assert!(input.bounds.height > 0.);
    type_into_build(&mut a, "fake.rs:1: café");
    assert!(key(&mut a, "enter"));
    assert_eq!(a.panels.input().unwrap().value(), "");
    type_into_build(&mut a, "fake.rs:2: second echo");
    assert!(key(&mut a, "enter"));
    assert!(key(&mut a, "ctrl+d"));
    assert!(a.panels.build_input.is_none());
    finish(&mut a);
    assert!(
        a.panels.output.contains("received fake.rs:1: café\n"),
        "{}",
        a.panels.output
    );
    assert!(a.panels.output.contains("saw EOF\n"));
    assert_eq!(a.panels.build_input_echo.len(), 2);
    assert_eq!(
        &a.panels.output[a.panels.build_input_echo[0].clone()],
        "fake.rs:1: café\n"
    );
    assert_eq!(a.builds.diagnostics.len(), 1);
    let diagnostic = &a.builds.diagnostics[0];
    assert_eq!(
        a.panels.output.lines().nth(diagnostic.output_line),
        Some("error.rs:2: actual")
    );
    assert_eq!(a.workspace.editor().text.to_string(), "editor contents");
}

#[cfg(unix)]
fn type_into_build(a: &mut App, text: &str) {
    a.handle_text_input(
        None,
        TextInput::Insert {
            text: text.into(),
            replacement: None,
        },
    );
}

#[cfg(unix)]
#[test]
fn build_panel_cancel_and_restart_clear_the_draft_and_pipe() {
    let mut a = app("", None);
    let run = json!({"cmd":["/bin/cat"],"interactive":true});
    named(&mut a, "exec", run.clone());
    type_into_build(&mut a, "not submitted");
    assert!(key(&mut a, "ctrl+c"));
    assert!(a.panels.build_input.is_none());
    finish(&mut a);
    assert!(a.panels.output.contains("[Cancelled]"));

    named(&mut a, "exec", run.clone());
    type_into_build(&mut a, "old draft");
    named(&mut a, "exec", run);
    assert_eq!(a.panels.input().unwrap().value(), "");
    type_into_build(&mut a, "new run");
    assert!(key(&mut a, "enter"));
    assert!(key(&mut a, "ctrl+d"));
    finish(&mut a);
    assert_eq!(a.panels.output.matches("new run\n").count(), 2);
    assert!(!a.panels.output.contains("draft"));
    assert!(a.panels.build_input.is_none());
}

#[test]
fn build_selector_adapter_synchronously_scores_stale_embedded_scopes() {
    let text = "<script>let value = \"text\";</script>";
    let mut a = app(text, None);
    a.workspace
        .set_file_type("Packages/HTML/HTML.sublime-syntax")
        .unwrap();
    a.workspace
        .editor_mut()
        .set_caret(text.find("text").unwrap() + 1, false);
    assert!(
        a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .unwrap()
            .scope_snapshot_at(a.workspace.editor().caret)
            .is_none()
    );
    let scopes = crate::build::Builds::caret_scopes(&a.workspace);
    let names = scopes.iter().map(|s| s.build_string()).collect::<Vec<_>>();
    assert!(
        names.iter().any(|s| s.starts_with("source.js")),
        "{names:?}"
    );
    a.workspace.build_systems = vec![
        vel_build::BuildSystem::parse(
            "excluded",
            r#"{"selector":"source.js - string","cmd":["true"]}"#,
        )
        .unwrap(),
        vel_build::BuildSystem::parse(
            "specific",
            r#"{"selector":"text.html source.js string","cmd":["true"]}"#,
        )
        .unwrap(),
        vel_build::BuildSystem::parse("general", r#"{"selector":"source.js","cmd":["true"]}"#)
            .unwrap(),
    ]
    .into();
    assert_eq!(
        crate::build::Builds::matching(&a.workspace)
            .iter()
            .map(|b| b.name.as_str())
            .collect::<Vec<_>>(),
        vec!["specific", "general"]
    );
}

#[test]
#[ignore = "explicit ragged build-output retention/streaming timing"]
fn ragged_build_output_timing_is_incremental_bounded_and_navigable() {
    let mut a = app("", None);
    let program = r#"BEGIN { for(i=1;i<=240000;i++) printf "fixture.rs:%d:1: %08d %s\n",i,i,substr("abcdefghijklmnopqrstuvwxyz",1,i%26+1) }"#;
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/awk",program],"quiet":true,"file_regex":"^([^:]+):([0-9]+):([0-9]+): (.*)$"}),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut samples = vec![];
    let mut incremental = false;
    while a.builds.task.is_some() {
        let at = Instant::now();
        if a.builds.poll(&mut a.panels) {
            samples.push(at.elapsed().as_secs_f64() * 1000.);
        }
        incremental |= a.builds.task.is_some() && !a.panels.output.is_empty();
        assert!(a.panels.output.len() <= 8 * 1024 * 1024);
        assert!(a.builds.diagnostics.len() <= 32768);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(incremental);
    assert!(a.panels.message.contains("240000 errors"));
    assert!(a.panels.output.starts_with("[output truncated]"));
    let lines = a.panels.output.lines().collect::<Vec<_>>();
    for diagnostic in &a.builds.diagnostics {
        assert!(
            lines[diagnostic.output_line]
                .starts_with(&format!("fixture.rs:{}:1:", diagnostic.line))
        );
    }
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "ROUND18_BUILD_OUTPUT polls={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3} retained_bytes={} diagnostics={}",
        samples.len(),
        samples[samples.len() / 2],
        samples[samples.len() * 95 / 100],
        samples[samples.len() - 1],
        a.panels.output.len(),
        a.builds.diagnostics.len()
    );
}

#[test]
fn build_memory_tracks_matching_sets_and_only_picker_choices() {
    let mut a = app("fn main() {}", None);
    let rust = || {
        vel_build::BuildSystem::from_value(
            "Rust",
            json!({"selector":"source.rust","cmd":["/bin/echo","RUST"],"quiet":true}),
        )
        .unwrap()
    };
    let python = || {
        vel_build::BuildSystem::from_value(
            "Python",
            json!({"selector":"source.python","cmd":["/bin/echo","PYTHON"],"quiet":true}),
        )
        .unwrap()
    };
    a.workspace.build_systems = vec![rust(), python()].into();
    set_syntax(&mut a, "Rust/Rust");
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "RUST\n");
    assert!(a.builds.choice.is_none());
    set_syntax(&mut a, "Python/Python");
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "PYTHON\n");
    assert!(a.builds.choice.is_none());
    a.workspace.build_systems.push(
        vel_build::BuildSystem::from_value(
            "RustB",
            json!({"selector":"source.rust","cmd":["/bin/echo","RUSTB"],"quiet":true}),
        )
        .unwrap(),
    );
    set_syntax(&mut a, "Rust/Rust");
    assert!(key(&mut a, "super+b"));
    assert!(a.builds.task.is_none());
    choose_build(&mut a, "RustB");
    finish(&mut a);
    assert_eq!(a.panels.output, "RUSTB\n");
    set_syntax(&mut a, "Python/Python");
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "PYTHON\n");
    set_syntax(&mut a, "Rust/Rust");
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "RUSTB\n");
    a.workspace.build_systems.retain(|b| b.name != "RustB");
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "RUST\n");
    set_syntax(&mut a, "Python/Python");
    named(&mut a, "set_build_system", json!({"name":"Rust"}));
    assert!(key(&mut a, "super+b"));
    finish(&mut a);
    assert_eq!(a.panels.output, "RUST\n");
}
pub(super) fn set_syntax(a: &mut App, syntax: &str) {
    named(
        a,
        "set_file_type",
        json!({"syntax":format!("Packages/{syntax}.sublime-syntax")}),
    );
}
fn choose_build(a: &mut App, query: &str) {
    a.panels.quick_input.set(query);
    let viewport = a.viewport();
    a.panels.edited(&mut a.workspace, viewport);
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    loop {
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        if !a.panels.quick.items.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(key(a, "enter"));
}
pub(super) fn caret_visible(a: &App) -> bool {
    let rect = a
        .view
        .rect_at(a.workspace.editor(), a.workspace.editor().caret);
    rect.y >= a.view.tab_height + 4. && rect.y + rect.height <= a.view.size.height - 4. + 0.001
}

#[test]
fn save_all_is_a_persisted_user_preference_and_exec_does_not_save() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("source");
    std::fs::write(&file, "old").unwrap();
    let mut a = app("", Some(&root));
    a.workspace
        .open(FileLocation {
            path: file.clone(),
            line: 1,
            column: 1,
        })
        .unwrap();
    a.sync_active_view();
    named(&mut a, "insert", json!({"characters":"new"}));
    named(
        &mut a,
        "exec",
        json!({"cmd":["/bin/cat","$file"],"quiet":true}),
    );
    finish(&mut a);
    assert_eq!(a.panels.output, "old");
    assert!(a.workspace.tabs[a.workspace.active].dirty());
    named(
        &mut a,
        "toggle_setting",
        json!({"setting":"save_all_on_build"}),
    );
    named(&mut a, "new_file", json!({}));
    named(&mut a, "insert", json!({"characters":"untitled"}));
    assert!(
        !a.workspace
            .editor()
            .settings
            .bool("save_all_on_build", true)
    );
    named(
        &mut a,
        "build",
        json!({"cmd":["/bin/echo","run"],"quiet":true}),
    );
    finish(&mut a);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
    a.workspace.wait_resources();
    let source =
        std::fs::read_to_string(root.join("Packages/User/Preferences.sublime-settings")).unwrap();
    assert_eq!(
        vel_config::json::Document::parse(&source).unwrap().value["save_all_on_build"],
        false
    );
    let restored = app("", Some(&root));
    assert!(
        !restored
            .workspace
            .editor()
            .settings
            .bool("save_all_on_build", true)
    );
    named(
        &mut a,
        "toggle_setting",
        json!({"setting":"save_all_on_build"}),
    );
    named(
        &mut a,
        "build",
        json!({"cmd":["/bin/echo","run"],"quiet":true}),
    );
    finish(&mut a);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "newold");
    assert!(a.workspace.tabs[a.workspace.active].path.is_none());
}
#[test]
fn build_context_does_not_mutate_settings_and_works_in_find_panel() {
    let mut a = app("line", None);
    named(&mut a, "exec", json!({"cmd":["/bin/sleep","30"]}));
    named(&mut a, "show_panel", json!({"panel":"find"}));
    let revision = a.workspace.editor().settings.revision();
    assert!(key(&mut a, "ctrl+c"));
    assert_eq!(a.workspace.editor().settings.revision(), revision);
    finish(&mut a);
    assert!(a.panels.output.contains("[Cancelled]"));
    assert!(
        !a.workspace
            .editor()
            .settings
            .bool("velocity_build_running", false)
    );
}
#[test]
fn signal_output_and_retention_hysteresis() {
    let mut a = app("", None);
    named(&mut a, "exec", json!({"cmd":["/bin/sh","-c","kill -9 $$"]}));
    finish(&mut a);
    assert!(
        a.panels.output.contains("with signal 9 (Killed)"),
        "{}",
        a.panels.output
    );
    named(
        &mut a,
        "exec",
        json!({"cmd":["/usr/bin/awk","BEGIN { for(i=0;i<200000;i++) print \"012345678901234567890123456789012345678901234567890123456789\" }"],"quiet":true}),
    );
    // Stall the UI until the worker has drained its pipes. Normal streaming
    // can trim the mirror's prefix without resetting it.
    let task = a.builds.task.as_ref().unwrap();
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while !task.finished() {
        assert!(Instant::now() < deadline, "build producer did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
    let dropped = task.events.stats().dropped_bytes;
    assert!(dropped > 0);
    a.panels.output_reset = false;
    a.builds.poll(&mut a.panels);
    assert!(a.panels.output_reset);
    assert!(
        a.panels
            .output
            .starts_with(&format!("[output truncated] ({dropped} bytes dropped)\n"))
    );
    finish(&mut a);
    assert!(a.panels.output.len() <= 8 * 1024 * 1024);
}

#[cfg(unix)]
#[test]
fn cancel_after_transport_drop_preserves_already_displayed_output_and_f4_results() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("flood");
    let script = dir.path().join("fixture.sh");
    std::fs::write(&script, r#"
/usr/bin/awk 'BEGIN { for(i=1;i<=323;i++) printf "fixture.rs:%d:1: initial diagnostic %08d\n",i,i }'
while [ ! -f flood ]; do /bin/sleep .01; done
/usr/bin/awk 'BEGIN { for(i=324;i<=600000;i++) printf "fixture.rs:%d:1: error %08d padding padding\n",i,i }'
exec /bin/sleep 20
"#).unwrap();
    let file = dir.path().canonicalize().unwrap().join("fixture.rs");
    std::fs::write(&file, "line\n".repeat(500)).unwrap();
    let mut a = app("", None);
    named(
        &mut a,
        "exec",
        json!({
            "cmd":["/bin/sh",script],
            "working_dir":dir.path(),
            "file_regex":r"^(\S+):(\d+):(\d+): (.*)$",
            "quiet":true,
        }),
    );
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.panels.build_results.len() < 323 {
        a.builds.poll(&mut a.panels);
        assert!(
            Instant::now() < deadline,
            "{}; {} results",
            a.panels.output,
            a.panels.build_results.len()
        );
        std::thread::park_timeout(Duration::from_millis(1));
    }
    let prefix = a.panels.output.clone();
    let results = a.panels.build_results.clone();
    std::fs::write(flag, "").unwrap();
    while a.builds.task.as_ref().unwrap().events.stats().dropped_bytes == 0 {
        assert!(Instant::now() < deadline);
        std::thread::park_timeout(Duration::from_millis(1));
    }
    a.panels.output_reset = false;
    assert!(key(&mut a, "ctrl+c"));
    finish(&mut a);
    assert!(a.panels.output.starts_with(&prefix));
    assert!(a.panels.output.contains("[output truncated]"));
    assert!(a.panels.output.contains("[Cancelled]"));
    assert_eq!(a.panels.build_results, results);
    assert!(!a.panels.output_reset);
    eprintln!(
        "cancelled flood: {} -> {} shown bytes; {} -> {} navigable diagnostics",
        prefix.len(),
        a.panels.output.len(),
        results.len(),
        a.panels.build_results.len()
    );
    assert!(key(&mut a, "f4"));
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_deref(),
        Some(file.as_path())
    );
}

#[test]
fn large_root_selector_build_avoids_a_full_caret_parse() {
    let mut a = app(&"fn main() {}\n".repeat(120000), None);
    set_syntax(&mut a, "Rust/Rust");
    a.workspace.build_systems = vec![
        vel_build::BuildSystem::from_value(
            "Rust",
            json!({"selector":"source.rust","cmd":["/bin/echo","ROOT"],"quiet":true}),
        )
        .unwrap(),
    ]
    .into();
    let at = a.workspace.editor().text.line_to_byte(119999);
    a.workspace.editor_mut().set_caret(at, false);
    let matching = crate::build::Builds::matching(&a.workspace);
    assert_eq!(matching.len(), 1);
    assert!(
        a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .unwrap()
            .scope_snapshot_at(at)
            .is_none()
    );
    let requests = crate::build::MATCHING_REQUESTS.with(|n| n.get());
    assert!(key(&mut a, "f7"));
    finish(&mut a);
    assert_eq!(
        crate::build::MATCHING_REQUESTS.with(|n| n.get()),
        requests + 1
    );
    named(&mut a, "set_build_system", json!({"name":"Rust"}));
    let requests = crate::build::MATCHING_REQUESTS.with(|n| n.get());
    assert!(key(&mut a, "f7"));
    finish(&mut a);
    assert_eq!(a.panels.output, "ROOT\n");
    assert_eq!(crate::build::MATCHING_REQUESTS.with(|n| n.get()), requests);
}

#[test]
#[ignore = "120,000-line automatic/explicit build-dispatch timing"]
fn build_matching_120000_lines_timing() {
    let mut a = app(&"fn main() {}\n".repeat(120000), None);
    set_syntax(&mut a, "Rust/Rust");
    let at = a.workspace.editor().text.line_to_byte(119999);
    a.workspace.editor_mut().set_caret(at, false);
    a.workspace.build_systems = vec![
        vel_build::BuildSystem::from_value(
            "Rust",
            json!({"selector":"source.rust","cmd":["/bin/true"]}),
        )
        .unwrap(),
    ]
    .into();
    let mut root = vec![];
    let mut embedded = vec![];
    for _ in 0..9 {
        let at = Instant::now();
        std::hint::black_box(crate::build::Builds::matching(&a.workspace));
        root.push(at.elapsed().as_secs_f64() * 1000.);
    }
    a.workspace.build_systems.push(
        vel_build::BuildSystem::from_value(
            "Embedded",
            json!({"selector":"source.rust string","cmd":["/bin/true"]}),
        )
        .unwrap(),
    );
    for _ in 0..9 {
        let at = Instant::now();
        std::hint::black_box(crate::build::Builds::matching(&a.workspace));
        embedded.push(at.elapsed().as_secs_f64() * 1000.);
    }
    root.sort_by(f64::total_cmp);
    embedded.sort_by(f64::total_cmp);
    println!(
        "BUILD_MATCHING_120000 root_median_ms={} embedded_budget_median_ms={} embedded_max_ms={}",
        root[4], embedded[4], embedded[8]
    );
}

#[test]
fn stalled_build_poll_preserves_tail_before_finished() {
    for (stall, count) in [(600, 1048), (1200, 1048), (2000, 1048), (3000, 7680)] {
        let mut a = app("", None);
        named(
            &mut a,
            "exec",
            json!({"cmd":["/usr/bin/awk",format!("BEGIN {{ for(i=0;i<{count};i++) printf \"%01024d\\n\", 0; print \"TAIL_MARKER\" }} ")]}),
        );
        std::thread::sleep(Duration::from_millis(stall));
        finish(&mut a);
        let tail = a
            .panels
            .output
            .find("TAIL_MARKER")
            .expect("consumer stall must not discard output");
        let finished = a.panels.output.find("[Finished").unwrap();
        assert!(tail < finished);
        assert_eq!(tail, count * 1025);
        assert!(!a.panels.output.contains("truncated"));
    }
}

#[test]
fn picker_remembers_multiple_matching_sets_and_signal_name() {
    let mut a = app("", None);
    a.workspace.build_systems = [
        ("RustA", "source.rust"),
        ("RustB", "source.rust"),
        ("PyA", "source.python"),
        ("PyB", "source.python"),
    ]
    .into_iter()
    .map(|(name, selector)| {
        vel_build::BuildSystem::from_value(
            name,
            json!({"selector":selector,"cmd":["/bin/echo",name],"quiet":true}),
        )
        .unwrap()
    })
    .collect();
    for (syntax, choice) in [("Rust/Rust", "RustB"), ("Python/Python", "PyA")] {
        set_syntax(&mut a, syntax);
        named(&mut a, "build", json!({"select":true}));
        choose_build(&mut a, choice);
        finish(&mut a);
        assert_eq!(a.panels.output, format!("{choice}\n"));
    }
    for (syntax, expected) in [
        ("Rust/Rust", "RustB"),
        ("Python/Python", "PyA"),
        ("Rust/Rust", "RustB"),
    ] {
        set_syntax(&mut a, syntax);
        assert!(key(&mut a, "super+b"));
        assert!(a.builds.task.is_some());
        finish(&mut a);
        assert_eq!(a.panels.output, format!("{expected}\n"));
    }
    named(
        &mut a,
        "exec",
        json!({"cmd":["/bin/sh","-c","kill -USR1 $$"]}),
    );
    finish(&mut a);
    assert!(
        a.panels
            .output
            .contains(&format!("with signal {} (SIGUSR1)", libc::SIGUSR1))
    );
    assert!(!a.panels.output.contains("Unknown"));
}
