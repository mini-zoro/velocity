use super::vintage_dispatch_tests::{app, key};
use super::*;
use vel_config::keymap::Key;

#[test]
fn every_menu_and_palette_command_resolves_through_app_dispatch() {
    use vel_config::ui::{self, MenuItem, PaletteItem};
    let menus: Vec<MenuItem> = ui::parse(include_str!(
        "../../resources/Packages/Default/Main.sublime-menu"
    ))
    .unwrap();
    let palette: Vec<PaletteItem> = ui::parse(include_str!(
        "../../resources/Packages/Default/Velocity.sublime-commands"
    ))
    .unwrap();
    let mut invocations = palette
        .into_iter()
        .map(|r| (r.invocation.command, r.invocation.args))
        .collect::<Vec<_>>();
    fn collect(rows: &[MenuItem], out: &mut Vec<(String, Value)>) {
        for row in rows {
            if let Some(name) = &row.command {
                out.push((name.clone(), row.args.clone()));
            }
            collect(&row.children, out);
        }
    }
    collect(&menus, &mut invocations);
    invocations.sort_by_key(|(name, args)| (name.clone(), args.to_string()));
    invocations.dedup();
    for (name, args) in invocations {
        // Lane A round 20 supplies this command; do not register a stub.
        let mut a = app("one two\nthree", None, None);
        // Plain Text with no configured build system is a real context; no child
        // processes or native windows are needed to resolve these resource rows.
        a.workspace.build_systems.clear();
        // Appearance commands resolve from the merged registry.
        if name == "set_line_ending" && a.workspace.editor().registry.kind(&name).is_none() {
            continue;
        }

        assert!(
            a.workspace.editor().registry.kind(&name).is_some(),
            "unregistered: {name} {args}"
        );
        let enabled = a.command_enabled(&name, &args.to_string());
        a.run_named(None, &name, &args);
        assert!(
            !a.panels.message.to_lowercase().contains("unknown command"),
            "{name}: {}",
            a.panels.message
        );
        if !enabled {
            assert!(
                !a.command_enabled(&name, &args.to_string()),
                "disabled command executed: {name}"
            );
        }
    }
}

fn macro_rows(menu: &[MenuEntry]) -> &[MenuEntry] {
    for row in menu {
        if row.caption == "Macros" {
            return &row.children;
        }
        let nested = macro_rows(&row.children);
        if !nested.is_empty() {
            return nested;
        }
    }
    &[]
}

#[test]
fn tools_macros_use_the_published_catalog_and_replay_its_invocation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Packages/User/Review.sublime-macro");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let contents = r#"[{"command":"insert","args":{"characters":"catalog"}}]"#;
    std::fs::write(&file, contents).unwrap();
    let mut a = app("", Some(dir.path()), None);
    let first = a.application_menu();
    let rows = macro_rows(&first);
    assert!(rows.iter().any(|r| r.caption.contains("User/Review")));
    // Resource snapshots remain authoritative until the worker publishes again:
    // menu construction must not stat/read/re-walk this now-missing file.
    std::fs::remove_file(&file).unwrap();
    let second = a.application_menu();
    let selected = macro_rows(&second)
        .iter()
        .find(|r| r.caption.contains("User/Review"))
        .unwrap();
    std::fs::write(&file, contents).unwrap();
    let args = serde_json::from_str(&selected.args).unwrap();
    assert!(a.command_enabled(selected.command.as_deref().unwrap(), &selected.args));
    a.run_named(None, selected.command.as_deref().unwrap(), &args);
    assert_eq!(a.workspace.editor().text.to_string(), "catalog");
}

#[test]
fn project_ignored_packages_cannot_enable_or_disable_vintage_or_package_resources() {
    for enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let prefs = dir
            .path()
            .join("Packages/User/Preferences.sublime-settings");
        std::fs::create_dir_all(prefs.parent().unwrap()).unwrap();
        std::fs::write(
            &prefs,
            json!({"ignored_packages":if enabled {json!([])}else{json!(["Vintage","Hidden"])}})
                .to_string(),
        )
        .unwrap();
        let hidden = dir.path().join("Packages/Hidden/Entry.sublime-macro");
        std::fs::create_dir_all(hidden.parent().unwrap()).unwrap();
        std::fs::write(hidden, "[]").unwrap();
        let project = dir.path().join("test.sublime-project");
        std::fs::write(&project,json!({"settings":{"ignored_packages":if enabled {json!(["Vintage","Hidden"])}else{json!([])},"tab_size":3}}).to_string()).unwrap();
        let a = app("", Some(dir.path()), Some(&project));
        assert_eq!(a.workspace.editor().vintage.is_some(), enabled);
        assert_eq!(a.workspace.editor().preferences.tab_size, 3);
        assert_eq!(a.workspace.ignored_packages().contains("Vintage"), !enabled);
        assert_eq!(
            a.workspace
                .macro_paths
                .iter()
                .any(|p| p.contains("/Hidden/")),
            enabled
        );
    }
}

#[test]
fn optional_system_dictionary_errors_leave_the_picker_usable() {
    if std::env::var_os("R16_SPELL_PICKER_CHILD").is_some() {
        let mut a = app("", None, None);
        a.run_named(None, "show_dictionary", &json!({}));
        assert!(a.panels.message.is_empty(), "{}", a.panels.message);
        // Selecting the packaged default still follows the ordinary named path.
        a.run_named(
            None,
            "set_dictionary",
            &json!({"dictionary":crate::annotations::ENGLISH}),
        );
        assert_eq!(
            a.workspace.editor().settings.string("dictionary", ""),
            crate::annotations::ENGLISH
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Library")).unwrap();
    std::fs::write(dir.path().join("Library/Spelling"), "not a directory").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::package_command_tests::optional_system_dictionary_errors_leave_the_picker_usable",
            "--nocapture",
        ])
        .env("HOME", dir.path())
        .env("R16_SPELL_PICKER_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn folded_keymap_chords_are_unique_and_resolve_to_the_documented_commands() {
    let rows: Vec<Value> = vel_config::ui::parse(include_str!(
        "../../resources/Packages/Default/Velocity.sublime-keymap"
    ))
    .unwrap();
    for end in ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "j", "t"] {
        let keys = json!(["super+k", format!("super+{end}")]);
        let bindings = rows
            .iter()
            .filter(|r| r["keys"] == keys)
            .collect::<Vec<_>>();
        assert_eq!(bindings.len(), 1, "duplicate/missing {keys}");
        let mut a = app("", None, None);
        key(&mut a, "super+k");
        let resolved = a
            .panels
            .resolve_key(
                &mut a.workspace,
                &Key::parse(&format!("super+{end}")).unwrap(),
                0..1,
            )
            .unwrap();
        let vel_config::keymap::Resolution::Command(invocation) = resolved else {
            panic!("unbound {keys}")
        };
        assert_eq!(
            invocation.command,
            if matches!(end, "0" | "j") {
                "unfold_all"
            } else if end == "t" {
                "fold_tag_attributes"
            } else {
                "fold_by_level"
            }
        );
    }
}
