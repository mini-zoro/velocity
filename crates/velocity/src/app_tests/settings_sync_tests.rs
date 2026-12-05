use super::sidebar_project_tests::{app_with_profile, sessions};
use super::*;

fn write(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_configured_folder_is_imported_before_settings_load_and_synced_on_demand() {
    let profile = tempfile::tempdir().unwrap();
    let cloud = tempfile::tempdir().unwrap();
    let user = profile.path().join("Packages/User");
    let folder = cloud.path().to_str().unwrap().to_owned();
    write(
        &user.join("Preferences.sublime-settings"),
        &format!("{{\"settings_sync_dir\": {folder:?}}}"),
    );
    // Another machine already shared a keymap and a font size through the folder.
    write(
        &cloud.path().join("Packages/User/Default.sublime-keymap"),
        r#"[{"keys":["ctrl+alt+j"],"command":"join_lines"}]"#,
    );
    let a = app_with_profile("", None, sessions(), Some(profile.path().to_owned()));
    // Startup imported the keymap before the configuration read.
    assert!(user.join("Default.sublime-keymap").is_file());
    // Startup exported this machine's Preferences to the folder.
    let mirrored = std::fs::read_to_string(
        cloud
            .path()
            .join("Packages/User/Preferences.sublime-settings"),
    )
    .unwrap();
    assert!(mirrored.contains("settings_sync_dir"));
    drop(a);

    // A later change on the other machine arrives with Sync Settings Now.
    write(
        &cloud.path().join("Packages/User/Notes.sublime-snippet"),
        "<snippet><content>note</content></snippet>",
    );
    let mut a = app_with_profile("", None, sessions(), Some(profile.path().to_owned()));
    std::fs::remove_file(user.join("Notes.sublime-snippet")).unwrap();
    a.run_named(None, "sync_settings", &json!({}));
    assert!(user.join("Notes.sublime-snippet").is_file());
    assert!(
        a.panels.message.contains("Imported 1"),
        "{}",
        &*a.panels.message
    );
    a.run_named(None, "sync_settings", &json!({}));
    assert!(
        a.panels.message.contains("Settings already in sync"),
        "{}",
        &*a.panels.message
    );
}

#[test]
fn sync_without_a_folder_explains_what_to_set() {
    let profile = tempfile::tempdir().unwrap();
    let mut a = app_with_profile("", None, sessions(), Some(profile.path().to_owned()));
    a.run_named(None, "sync_settings", &json!({}));
    assert!(
        a.panels.message.contains("Settings Sync Folder"),
        "{}",
        &*a.panels.message
    );
    // Nothing is created without a folder.
    assert!(!profile.path().join(".velocity-sync.json").exists());
}
