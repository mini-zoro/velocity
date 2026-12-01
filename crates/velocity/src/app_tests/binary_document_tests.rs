use super::sidebar_project_tests::{
    app, app_with_profile, key, prefs, sessions, type_in_panel, until, until_within,
};
use super::*;
use vel_config::keymap::Key;

#[test]
fn real_loader_opens_image_and_keeps_nonmatching_hex() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("two.png");
    image::RgbaImage::from_pixel(2, 3, image::Rgba([0, 120, 255, 255]))
        .save(&image)
        .unwrap();
    let bin = dir.path().join("data.bin");
    std::fs::copy(&image, &bin).unwrap();
    let mut a = app("", None, sessions());
    a.open_received_paths(&[image]).unwrap();
    until(&mut a, |a| a.view.image_preview.image().is_some());
    let preview = a.view.image_preview.image().unwrap();
    assert_eq!((preview.width, preview.height), (2, 3));
    assert!(a.workspace.editor().read_only);
    assert!(a.view.scene(a.workspace.editor()).layers.iter().flat_map(|l| &l.surfaces)
        .any(|s| matches!(s, vel_render::scene::Surface::Image(i) if i.image.logical_size == [2., 3.])));
    a.open_received_paths(&[bin]).unwrap();
    until(&mut a, |a| a.workspace.editor().binary.is_some());
    assert!(a.view.image_preview.image().is_none());
}

#[test]
fn status_labels_binary_without_offering_text_syntax() {
    use crate::panels::STATUS;
    let files = tempfile::tempdir().unwrap();
    let bin = files.path().join("data.bin");
    std::fs::write(&bin, [0, 255, 0, 33]).unwrap();
    let mut a = app("", None, sessions());
    a.open_received_paths(&[bin]).unwrap();
    until(&mut a, |a| a.workspace.editor().binary.is_some());
    for (lang, label) in [("en", "Binary"), ("zh-Hans", "二进制")] {
        a.workspace
            .settings
            .set(Layer::User, "ui_language", json!(lang));
        a.workspace.sync_ui_language();
        a.content = a.panels.layout(a.window_size);
        let mut scene = vel_render::scene::Scene::default();
        a.panels.paint(&a.workspace, &mut scene);
        let top = a.window_size.height - STATUS * a.panels.ui_scale;
        let run = scene
            .layers
            .iter()
            .flat_map(|layer| &layer.text)
            .find(|run| f64::from(run.baseline) > top && run.text.as_str() == label)
            .expect(label);
        a.handle_mouse_event(
            None,
            MouseEvent {
                button: 0,
                kind: MouseKind::Down,
                position: Point {
                    x: f64::from(run.x) + 1.,
                    y: top + 5.,
                },
                click_count: 1,
                modifiers: Modifiers(0),
                timestamp: 0.,
            },
        );
        assert!(
            a.panels.overlay.is_none(),
            "{lang}: binary label is not a syntax control"
        );
    }
}

#[test]
fn hidden_image_decode_is_cancelled_and_folder_edits_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let image = root.join("IMAGE.PNG");
    image::RgbImage::new(5000, 5000)
        .save_with_format(&image, image::ImageFormat::Png)
        .unwrap();
    let folder = root.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let project = root.join("image.sublime-project");
    std::fs::write(&project, "{}").unwrap();
    let mut a = app("", Some(project.clone()), sessions());
    a.panels.review.native_context = true;
    // Kept in flight until cancelled: the decode worker is shared by the whole suite.
    let held = crate::open_requests::hold::until_cancelled(&image);
    a.run_named(None, "open_file", &json!({"file":image}));
    until_within(&mut a, Duration::from_secs(180), |a| {
        a.view.image_preview.busy()
    });
    let cancelled = a.view.image_preview.cancellation_flag().unwrap();
    assert!(!cancelled.load(Ordering::Acquire));
    a.run_named(None, "add_folder", &json!({"dir":folder}));
    a.run_named(None, "new_file", &json!({}));
    assert!(cancelled.load(Ordering::Acquire));
    // The worker may not have reached the job before it was cancelled (CI runs every
    // image test on the one shared worker); either way the decode never published.
    drop(held);
    until(&mut a, |a| {
        a.workspace.folders.iter().any(|f| f.path == folder)
    });
    assert!(a.view.image_preview.image().is_none());
    assert_eq!(
        vel_session::project::Project::load(&project)
            .unwrap()
            .folders[0]
            .path,
        Path::new("folder")
    );
}

#[test]
fn hex_and_image_carets_do_not_break_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = app("starting text", None, sessions());
    let image = dir.path().join("PHOTO.JPG");
    image::RgbImage::new(8, 9)
        .save_with_format(&image, image::ImageFormat::Jpeg)
        .unwrap();
    let hex = dir.path().join("data.bin");
    std::fs::write(&hex, [0, 0xff, 0xfe, 0, 0xf7, 10, 13].repeat(19)).unwrap();
    for (i, path) in [image, hex].into_iter().enumerate() {
        a.run_named(None, "open_file", &json!({"file":path}));
        until(&mut a, |a| a.workspace.editor().binary.is_some());
        if i == 0 {
            until(&mut a, |a| a.view.image_preview.image().is_some());
        }
        key(&mut a, "right");
        let byte = a.workspace.editor().caret;
        assert!(byte > 0);
        for chord in [
            "super+e",
            "super+shift+e",
            "super+alt+g",
            "super+alt+shift+g",
        ] {
            key(&mut a, chord);
            assert_eq!(a.workspace.editor().caret, byte);
            assert!(a.panels.message.contains("Text search is unavailable"));
        }
        key(&mut a, "super+a");
        assert!(a.workspace.editor().caret > 0);
        a.run_named(None, "show_panel", &json!({"panel":"find"}));
        a.run_named(None, "hide_panel", &json!({"cancel":true}));
        a.run_named(None, "move_to", &json!({"to":"eof"}));
        a.run_named(None, "goto_line", &json!({}));
        std::hint::black_box(a.scene());
        assert!(a.panels.input().is_some());
        key(&mut a, "super+a");
        type_in_panel(&mut a, "0x40");
        key(&mut a, "enter");
        assert_eq!(a.workspace.editor().caret, 0x40);
        for query in [":5", "@", "#word"] {
            key(&mut a, "super+p");
            type_in_panel(&mut a, query);
            std::hint::black_box(a.scene());
            assert!(a.panels.message.contains("Text navigation is unavailable"));
            assert_eq!(a.workspace.editor().caret, 0x40);
            key(&mut a, "escape");
        }
        key(&mut a, "left");
        a.run_named(None, "show_overlay", &json!({"overlay":"goto"}));
        key(&mut a, "escape");
        let document = dir.path().join(format!("new{i}.txt"));
        std::fs::write(&document, "ordinary text").unwrap();
        a.run_named(None, "open_file", &json!({"file":document}));
        until(&mut a, |a| a.workspace.editor().text == "ordinary text");
        a.run_named(None, "jump_back", &json!({}));
        a.run_named(None, "next_view", &json!({}));
        a.run_named(None, "prev_view", &json!({}));
    }
}

#[test]
#[ignore = "exercises the whole packaged command palette and keymap on binary sheets"]
fn hex_image_default_command_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let settings = prefs(
        profile.path(),
        &json!({"index_files":false,"update_system_recent_files":false}),
    );
    let image = dir.path().join("picture.png");
    image::RgbImage::new(10, 12).save(&image).unwrap();
    // Recognized binary signatures keep the repeating payload from looking
    // like BOM-less UTF-16 to the real loader.
    let payload = [0, 0xff, 0xfe, 0, 0xf7, 10, 13].repeat(270);
    let binary = [b"\x7fELF".as_slice(), &payload].concat();
    let corrupt = [b"\x89PNG\r\n\x1a\n".as_slice(), &payload].concat();
    std::fs::write(dir.path().join("data.bin"), &binary).unwrap();
    std::fs::write(dir.path().join("corrupt.png"), &corrupt).unwrap();
    let map = vel_config::json::Document::parse(include_str!(
        "../../resources/Packages/Default/Velocity.sublime-keymap"
    ))
    .unwrap();
    let bindings = map.value.as_array().unwrap();
    assert!(!bindings.is_empty());
    let root = dir.path().canonicalize().unwrap();
    for name in ["data.bin", "picture.png", "corrupt.png"] {
        let file = root.join(name);
        for position in ["right", "super+a", "eof"] {
            let mut a = app_with_profile("", None, sessions(), Some(profile.path().into()));
            let palette = a.workspace.palette.clone();
            assert!(palette.len() > 100);
            for (i, binding) in bindings
                .iter()
                .map(Some)
                .chain(palette.iter().map(|_| None))
                .enumerate()
            {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    a.panels.cancel_overlay(&mut a.workspace);
                    a.run_named(None, "hide_panel", &json!({"cancel":true}));
                    // Reopen with Encoding and similar commands may turn the fixture
                    // into a text tab. Do not carry that choice into the next case.
                    if let Some(index) = a.workspace.tabs.iter().position(|tab| {
                        tab.path.as_deref() == Some(&file)
                            && (tab.editor.binary.is_none() || tab.loading.is_some())
                    }) {
                        a.workspace.close(index).unwrap();
                    }
                    a.run_named(None, "open_file", &json!({"file":file}));
                    until(&mut a, |a| {
                        let tab = &a.workspace.tabs[a.workspace.active];
                        tab.path.as_deref() == Some(&file) && tab.editor.binary.is_some()
                    });
                    if name == "picture.png" {
                        until(&mut a, |a| a.view.image_preview.image().is_some());
                    }
                    a.panels.focus_editor_for_context();
                    a.workspace.editor_mut().keymap.cancel();
                    a.run_named(None, "move_to", &json!({"to":"bof"}));
                    if position == "eof" {
                        a.run_named(None, "move_to", &json!({"to":"eof"}));
                    } else {
                        key(&mut a, position);
                    }
                    assert!(a.workspace.editor().caret > 0);
                    if let Some(binding) = binding {
                        for part in binding["keys"].as_array().unwrap() {
                            a.dispatch_key_binding(
                                None,
                                &Key::parse(part.as_str().unwrap()).unwrap(),
                                Instant::now(),
                                0..0,
                            );
                        }
                    } else {
                        let command = &palette[i - bindings.len()].invocation;
                        a.run_named(None, &command.command, &command.args);
                    }
                    std::hint::black_box(a.scene());
                }));
                if let Err(payload) = result {
                    eprintln!(
                        "panicked for {name}, {position}, {:?}, {:?}",
                        binding,
                        i.checked_sub(bindings.len()).and_then(|i| palette.get(i)),
                    );
                    std::panic::resume_unwind(payload);
                }
            }
            // Restore options a palette command may have changed before the next app.
            std::fs::write(
                &settings,
                json!({"index_files":false,"update_system_recent_files":false}).to_string(),
            )
            .unwrap();
            eprintln!(
                "{name}, {position}: {} bindings and {} palette entries",
                bindings.len(),
                palette.len()
            );
        }
    }
}
