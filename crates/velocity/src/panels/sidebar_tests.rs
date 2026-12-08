//! Sidebar preview, tree motion and file-list settings.
use super::*;
use std::time::Duration;
use vel_config::settings::Layer as SettingLayer;
use vel_text::Text;
fn fixture(root: &Path) -> (Workspace, Panels) {
    let mut w = Workspace::new(Text::new(), None, None, false).unwrap();
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "tree_animation_enabled", json!(false));
    let mut p = Panels::new(&w, false);
    p.add_folder(&mut w, root.into()).unwrap();
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while p.side_rows.len() < 3 {
        p.poll(&mut w, 0..1);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    p.layout(Size {
        width: 1000.,
        height: 800.,
    });
    (w, p)
}
fn click(w: &mut Workspace, p: &mut Panels, path: &Path, double: bool) {
    p.layout(Size {
        width: 1000.,
        height: 800.,
    });
    let position = p.test_sidebar_point(w, path);
    for down in [true, false] {
        p.mouse(w, position, down, double, false, 0..1).unwrap();
    }
}
#[test]
fn sidebar_preview_setting_replacement_promotion_and_session_recent_files() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().canonicalize().unwrap().join("a.txt");
    let second = dir.path().canonicalize().unwrap().join("b.txt");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&second, "second").unwrap();
    let (mut w, mut p) = fixture(dir.path());
    let origin = w.tabs[w.active].sheet;
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "preview_on_click", json!(false));
    click(&mut w, &mut p, &first, false);
    assert_eq!(w.tabs[w.active].sheet, origin);
    assert_eq!(p.side_selected, 1);
    click(&mut w, &mut p, &first, true);
    assert_eq!(w.tabs[w.active].path.as_ref(), Some(&first));
    assert!(!w.tabs[w.active].transient);
    assert!(w.recent_files.contains(&first));
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "preview_on_click", json!(true));
    click(&mut w, &mut p, &second, false);
    assert!(w.tabs[w.active].transient);
    assert!(!w.recent_files.contains(&second));
    let preview = w.tabs[w.active].sheet;
    let (snapshot, documents) = w.snapshot().unwrap();
    assert!(!snapshot.sheets.iter().any(|s| s.id == preview));
    assert!(
        !snapshot
            .workbench
            .groups
            .iter()
            .any(|g| g.sheets.contains(&preview))
    );
    assert!(!documents.iter().any(|d| d.path.as_ref() == Some(&second)));
    click(&mut w, &mut p, &first, false);
    assert!(w.tabs.iter().any(|t| t.sheet == preview));
    assert!(
        !w.tabs[w.active].transient,
        "permanent tabs must not become previews"
    );
    click(&mut w, &mut p, &second, true);
    assert!(!w.tabs[w.active].transient);
    assert!(w.recent_files.contains(&second));
    w.close(w.active).unwrap();
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "preview_on_click", json!("only_left"));
    click(&mut w, &mut p, &second, false);
    assert!(w.tabs[w.active].transient);
    w.editor_mut()
        .run("insert", &json!({"characters":"dirty"}))
        .unwrap();
    w.sync_shared();
    assert!(!w.tabs[w.active].transient);
    assert!(w.recent_files.contains(&second));
    let dirty = w.tabs[w.active].sheet;
    click(&mut w, &mut p, &first, false);
    assert!(w.tabs.iter().any(|t| t.sheet == dirty && t.dirty()));
    w.close(w.sheet_index(dirty).unwrap()).unwrap();
    click(&mut w, &mut p, &second, false);
    assert!(w.tabs[w.active].transient);
    w.save(w.active, None).unwrap();
    assert!(!w.tabs[w.active].transient);
}
#[test]
fn sidebar_next_preview_replaces_only_clean_transient_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let paths = [
        dir.path().canonicalize().unwrap().join("a.txt"),
        dir.path().canonicalize().unwrap().join("b.txt"),
        dir.path().canonicalize().unwrap().join("c.txt"),
    ];
    for path in &paths {
        std::fs::write(path, "text").unwrap();
    }
    let (mut w, mut p) = fixture(dir.path());
    click(&mut w, &mut p, &paths[0], false);
    let preview = w.tabs[w.active].sheet;
    click(&mut w, &mut p, &paths[1], false);
    assert!(w.sheet_index(preview).is_none());
    assert!(!w.recent_files.contains(&paths[0]));
    click(&mut w, &mut p, &paths[1], true);
    let pinned = w.tabs[w.active].sheet;
    click(&mut w, &mut p, &paths[2], false);
    assert!(w.sheet_index(pinned).is_some());
    assert!(!w.tabs[w.sheet_index(pinned).unwrap()].transient);
}
#[test]
fn tree_motion_expand_collapse_repetition_disabled_and_reduce_motion() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().canonicalize().unwrap().join("folder")).unwrap();
    std::fs::write(dir.path().canonicalize().unwrap().join("other.txt"), "text").unwrap();
    std::fs::write(
        dir.path().canonicalize().unwrap().join("folder/child.txt"),
        "text",
    )
    .unwrap();
    let (mut w, mut p) = fixture(dir.path());
    let folder = dir.path().canonicalize().unwrap().join("folder");
    for (enabled, reduce) in [(false, false), (true, false), (true, true)] {
        w.editor_mut()
            .settings
            .set(SettingLayer::View, "tree_animation_enabled", json!(enabled));
        w.themes.ui.borrow_mut().set_accessibility_preferences(
            vel_platform::accessibility::Preferences {
                reduce_motion: reduce,
                increase_contrast: false,
            },
        );
        for _ in 0..4 {
            p.side_selected = p.side_rows.iter().position(|r| r.path == folder).unwrap();
            p.activate_side(&mut w, false).unwrap();
            let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
            while p.loading.contains(&folder) {
                p.poll(&mut w, 0..1);
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(p.tree_motion.is_some(), enabled && !reduce);
            if let Some((start, _)) = &p.tree_motion {
                let end = *start + Duration::from_secs(1);
                for i in 0..p.side_rows.len() {
                    assert_eq!(p.tree_row_position(i, end), i as f64);
                }
            }
            p.paint(&w, &mut Scene::default());
        }
    }
}
#[test]
fn tree_motion_never_overlaps_rows_on_expand_collapse_or_offscreen_pull_in() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let scripts = root.join("scripts");
    std::fs::create_dir(&scripts).unwrap();
    for n in 0..16 {
        std::fs::write(scripts.join(format!("item_{n:02}.sh")), "echo ok\n").unwrap();
    }
    for n in 0..10 {
        std::fs::write(root.join(format!("tail_{n:02}.txt")), "tail\n").unwrap();
    }
    let (mut w, mut p) = fixture(dir.path());
    // Short viewport (10 rows = 240px) so expanding `scripts` pushes `tail_*` off-screen.
    p.layout(Size {
        width: 900.,
        height: 270.,
    });
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "tree_animation_enabled", json!(true));

    let assert_disjoint_across_transition = |p: &Panels| {
        let (started, _) = p.tree_motion.as_ref().expect("active tree motion");
        for step in 0..=20 {
            let at = *started + Duration::from_millis(step * 7);
            let ease = p.tree_motion_ease(at);
            let mut intervals: Vec<(usize, f64, f64)> = Vec::new();
            for i in 0..p.side_rows.len() {
                let (pos, clip) = p.tree_row_frame(i, ease);
                let (y0, y1) = match clip {
                    Some((ct, cb)) => (pos.max(ct), (pos + 1.).min(cb)),
                    None => (pos, pos + 1.),
                };
                if y1 > y0 + 1e-6 {
                    intervals.push((i, y0, y1));
                }
            }
            for pair in intervals.windows(2) {
                let (i0, a0, a1) = pair[0];
                let (i1, b0, b1) = pair[1];
                assert!(
                    a1 <= b0 + 1e-6,
                    "step {step}: row {i0} [{a0:.4}, {a1:.4}] overlapped row {i1} [{b0:.4}, {b1:.4}]"
                );
            }
        }
    };

    // 1. Expand `scripts`: children reveal inside curtain without overlapping `scripts` or `tail_*`.
    p.side_selected = p.side_rows.iter().position(|r| r.path == scripts).unwrap();
    p.activate_side(&mut w, false).unwrap();
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while p.loading.contains(&scripts) {
        p.poll(&mut w, 0..1);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_disjoint_across_transition(&p);

    // Let expansion settle, then collapse `scripts`: `tail_*` were below the 270px viewport
    // and must slide upward from below rather than flying down from root row 0.
    p.tree_motion = None;
    p.side_selected = p.side_rows.iter().position(|r| r.path == scripts).unwrap();
    p.activate_side(&mut w, false).unwrap();
    assert_disjoint_across_transition(&p);
    let (started, _) = p.tree_motion.as_ref().unwrap();
    let tail_idx = p
        .side_rows
        .iter()
        .position(|r| r.path == root.join("tail_05.txt"))
        .unwrap();
    let start_pos = p.tree_row_position(tail_idx, *started + Duration::from_millis(5));
    assert!(
        start_pos > tail_idx as f64 + 1.,
        "off-screen sibling should slide up from below, got {start_pos} for target {tail_idx}"
    );

    // 3. Interrupt mid-collapse by re-expanding immediately: still strictly disjoint.
    p.side_selected = p.side_rows.iter().position(|r| r.path == scripts).unwrap();
    p.activate_side(&mut w, false).unwrap();
    assert_disjoint_across_transition(&p);
}
#[test]
fn tree_motion_stays_viewport_bounded_and_skips_offscreen_churn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    std::fs::write(root.join("b.txt"), "b").unwrap();
    let (mut w, mut p) = fixture(dir.path());
    p.layout(Size {
        width: 900.,
        height: 600.,
    });
    w.editor_mut()
        .settings
        .set(SettingLayer::View, "tree_animation_enabled", json!(true));

    let near = root.join("near_dir");
    let far = root.join("zz_far_dir");
    let mut root_entries: Vec<Entry> = (0..5_000)
        .map(|n| Entry {
            path: if n == 0 {
                near.clone()
            } else if n == 4_999 {
                far.clone()
            } else {
                root.join(format!("mid_{n:04}.rs"))
            },
            directory: n == 0 || n == 4_999,
        })
        .collect();
    sort_sidebar_entries(&mut root_entries);
    p.children.insert(root.clone(), root_entries);
    p.children.insert(
        near.clone(),
        (0..5_000)
            .map(|n| Entry {
                path: near.join(format!("child_{n:04}.rs")),
                directory: false,
            })
            .collect(),
    );
    p.children.insert(
        far.clone(),
        vec![Entry {
            path: far.join("leaf.rs"),
            directory: false,
        }],
    );
    p.rebuild_side(&w);
    p.tree_motion = None;

    // Expanding a 5,000-child folder near the top keeps TreeMotion bounded to O(visible) rows.
    p.expanded.insert(near.clone());
    p.rebuild_side(&w);
    let (_, motion) = p.tree_motion.as_ref().expect("near folder animates");
    assert!(
        motion.rows.len() <= 256,
        "expected O(visible) motion window, got {} rows",
        motion.rows.len()
    );
    p.paint(&w, &mut Scene::default());

    // Toggling an off-screen folder 10,000 rows below the viewport triggers zero tree motion.
    p.tree_motion = None;
    p.expanded.insert(far);
    p.rebuild_side(&w);
    assert!(
        p.tree_motion.is_none(),
        "off-screen tree changes must not schedule viewport animation frames"
    );
}
#[test]
fn index_files_toggle_leaves_searchable_file_lists_including_gitignored_target() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().canonicalize().unwrap().join("target")).unwrap();
    std::fs::write(
        dir.path().canonicalize().unwrap().join("a.rs"),
        "fn a() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().canonicalize().unwrap().join("target/ignored.rs"),
        "fn ignored() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().canonicalize().unwrap().join(".gitignore"),
        "target/\n",
    )
    .unwrap();
    let (mut w, mut p) = fixture(dir.path());
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while !p
        .file_paths
        .iter()
        .any(|f| f.ends_with("target/ignored.rs"))
    {
        p.poll(&mut w, 0..1);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let files = p.file_paths.clone();
    for enabled in [false, true, false] {
        // Indexing is application-global; view-local preferences intentionally do not restart it.
        w.settings
            .set(SettingLayer::User, "index_files", json!(enabled));
        p.poll(&mut w, 0..1);
        if !enabled {
            assert!(p.intel.projects.is_empty());
        }
        assert_eq!(p.file_paths, files);
    }
}
