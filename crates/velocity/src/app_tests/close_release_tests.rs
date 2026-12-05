//! Closing a tab must ask the platform for its pages without touching the
//! documents that stay open.
use super::memory_soak_tests::{app, named};
use super::*;

fn open(a: &mut App, path: &Path) -> u64 {
    named(a, "open_file", json!({ "file": path }));
    let name = path.file_name().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        a.poll_workspace_model();
        a.sync_active_view();
        let _ = a.scene();
        let tab = &a.workspace.tabs[a.workspace.active];
        // The open path is canonicalized, so match the fixture's file name.
        if tab.path.as_ref().and_then(|p| p.file_name()) == Some(name.as_os_str())
            && tab.loading.is_none()
            && !tab.editor.text.is_empty()
        {
            return tab.sheet;
        }
        assert!(Instant::now() < deadline, "file did not finish opening");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let large = dir.path().join("large.txt");
    let text = "line for the close release test\n".repeat(50_000);
    std::fs::write(&large, &text).unwrap();
    let small = dir.path().join("small.txt");
    std::fs::write(&small, "keep this buffer\n").unwrap();
    (dir, large, small, text)
}

#[test]
fn closing_the_last_view_of_a_large_document_requests_a_release() {
    let (_dir, large, small, _) = fixture();
    let mut a = app();
    let small_sheet = open(&mut a, &small);
    let large_sheet = open(&mut a, &large);
    let before = vel_platform::memory_pressure::close_release_requests();

    named(&mut a, "close_file", json!({}));

    assert!(a.workspace.sheet_index(large_sheet).is_none());
    assert_eq!(
        vel_platform::memory_pressure::close_release_requests(),
        before + 1
    );
    // The document that stayed open is untouched, including its undo text.
    let index = a.workspace.sheet_index(small_sheet).unwrap();
    assert_eq!(
        a.workspace.tabs[index].editor.text.to_string(),
        "keep this buffer\n"
    );
    assert_eq!(
        a.workspace.tabs[index].editor.buffer.text().to_string(),
        "keep this buffer\n"
    );
    // The closed sheet's parked view is not retained by the app cache.
    a.sync_active_view();
    assert!(!a.sheet_views.contains_key(&large_sheet));
}

#[test]
fn closing_a_clone_keeps_the_shared_text_and_does_not_release_it() {
    let (_dir, large, _, text) = fixture();
    let mut a = app();
    let original = open(&mut a, &large);
    named(&mut a, "clone_file", json!({}));
    assert_eq!(
        a.workspace.tabs.len(),
        2,
        "the clone should be a second tab"
    );
    let before = vel_platform::memory_pressure::close_release_requests();

    named(&mut a, "close_file", json!({}));

    // The other view still owns the document, so nothing was freed.
    assert_eq!(
        vel_platform::memory_pressure::close_release_requests(),
        before
    );
    let index = a.workspace.sheet_index(original).unwrap();
    assert_eq!(a.workspace.tabs[index].editor.text.to_string(), text);
}

#[test]
fn closing_a_small_document_does_not_ask_for_a_release() {
    let (_dir, _, small, _) = fixture();
    let mut a = app();
    let sheet = open(&mut a, &small);
    let before = vel_platform::memory_pressure::close_release_requests();

    named(&mut a, "close_file", json!({}));

    assert!(a.workspace.sheet_index(sheet).is_none());
    assert_eq!(
        vel_platform::memory_pressure::close_release_requests(),
        before
    );
}
