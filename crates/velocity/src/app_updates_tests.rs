use super::*;
use std::time::SystemTime;
use vel_update::{Install, Offer, Platform, State};

fn fixture(data: &Path, recovered: bool) -> App {
    let options = Options::default();
    let now = Instant::now();
    let sessions = crate::session::Sessions::new(None);
    let sessions = std::rc::Rc::new(std::cell::RefCell::new(sessions));
    sessions.borrow_mut().updates = Some(updates::Updates::new(data.into(), now, None, recovered));
    App::new(
        options.clone(),
        Clock::new(now, SystemTime::now()),
        Reporter::for_options(&options, now).unwrap(),
        Workspace::new_with_preferred_languages(
            vel_text::Text::from("draft\n"),
            Some(data.into()),
            false,
            &["en"],
        )
        .unwrap(),
        Arc::new(AtomicBool::new(false)),
        sessions,
    )
}

fn update(app: &App, f: impl FnOnce(&mut updates::Updates)) {
    f(app.sessions.borrow_mut().updates.as_mut().unwrap());
}

fn pump(app: &App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut busy = false;
        update(app, |updates| {
            updates.poll(true, vel_update::UpdateSource::default(), Instant::now());
            busy = updates.worker_busy();
        });
        if !busy {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "waiting for offline updater fixture"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn context() -> PromptContext {
    PromptContext {
        active: true,
        key: true,
        visible: true,
        explicit_target: true,
        automatic_enabled: true,
        quiet_for: Duration::from_secs(2),
        ..PromptContext::default()
    }
}

fn present(app: &App, fake: impl FnOnce(Dialog) -> usize) -> Option<Option<String>> {
    present_update_prompt(
        &app.sessions,
        &app.workspace.translations,
        context(),
        app.session_id,
        fake,
    )
}

fn offer() -> Offer {
    Offer::test_offer(
        "9.0.0",
        "## Install\n* Don't show installer instructions\n\n## What's Changed\n* Faster launch by @alice in https://github.com/mini-zoro/velocity/pull/1",
    )
}

fn available(app: &App, install: Result<Install, Reason>, manual: bool) {
    update(app, |u| {
        u.fixture_checked(manual, Ok(Some(Notice::Available(offer(), install))))
    });
    if manual {
        assert_eq!(
            app.update_label().unwrap().pill.as_deref(),
            Some("Checking…")
        );
    }
    pump(app);
    assert_eq!(app.update_label().unwrap().pill.as_deref(), Some("↑ 9.0.0"));
}

#[test]
fn update_dialog_later_and_close_keep_notice_and_claim_excludes_a_second_window() {
    for choice in [1, usize::MAX] {
        let data = tempfile::tempdir().unwrap();
        let app = fixture(data.path(), false);
        available(&app, Err(Reason::NotWritable), false);
        let other_window = app.sessions.clone();
        assert_eq!(
            present(&app, |dialog| {
                assert_eq!(dialog.title.as_str(), "Velocity 9.0.0 is available");
                assert!(dialog.detail.contains("install folder is not writable"));
                assert!(dialog.detail.contains("Faster launch"));
                assert!(!dialog.detail.contains("installer instructions"));
                assert_eq!(
                    dialog
                        .buttons
                        .iter()
                        .map(UiText::as_str)
                        .collect::<Vec<_>>(),
                    ["Open Release Page", "Later", "Skip This Version"]
                );
                // Like a nested event loop, this reenters from another eligible
                // window. It can borrow sessions, but it can't present the claim.
                assert!(
                    present_update_prompt(
                        &other_window,
                        &app.workspace.translations,
                        context(),
                        app.session_id + 1,
                        |_| panic!("second dialog")
                    )
                    .is_none()
                );
                choice
            }),
            Some(None)
        );
        assert_eq!(app.update_label().unwrap().pill.as_deref(), Some("↑ 9.0.0"));
        pump(&app);
        assert!(app.update_label().unwrap().actionable);
        assert!(
            State::load(data.path())
                .prompted_at(&offer().version)
                .is_some()
        );
        assert!(present(&app, |_| panic!("prompted twice on one check")).is_none());
    }
}

#[test]
fn update_dialog_release_page_keeps_pill_and_skip_removes_it() {
    let data = tempfile::tempdir().unwrap();
    let app = fixture(data.path(), false);
    available(&app, Err(Reason::ManualInstall), false);
    assert_eq!(present(&app, |_| 0), Some(Some(offer().notes())));
    pump(&app);
    assert!(app.update_label().unwrap().actionable);

    // The loopback Client test checks that this previously skipped release is
    // offered by manual checks. On the UI side Skip consumes the offer and pill.
    available(&app, Err(Reason::ManualInstall), true);
    assert_eq!(present(&app, |_| 2), Some(None));
    assert!(app.update_label().is_none());
    pump(&app);
    assert!(app.update_label().is_none());
}

#[test]
fn update_dialog_restart_starts_download_and_reports_failure() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("profile");
    let portable = temp.path().join("portable");
    std::fs::create_dir_all(portable.join("Resources")).unwrap();
    for name in ["velocity.exe", "vel.exe", "README-Windows.txt"] {
        std::fs::write(portable.join(name), b"fixture").unwrap();
    }
    std::fs::write(
        portable.join("Resources/build-info.json"),
        json!({"version": updates::VERSION, "target": "x86_64-pc-windows-msvc"}).to_string(),
    )
    .unwrap();
    let install = Install::detect(
        &portable.join("velocity.exe"),
        Platform::Windows,
        updates::VERSION,
    )
    .unwrap();
    let app = fixture(&data, false);
    update(&app, |u| u.fixture_stage_failure(Reason::Checksum));
    available(&app, Ok(install), true);
    assert_eq!(
        present(&app, |dialog| {
            assert_eq!(dialog.buttons[0].as_str(), "Update and Restart");
            assert!(dialog.detail.contains("unsaved changes come back"));
            0
        }),
        Some(None)
    );
    assert_eq!(
        app.update_label().unwrap().pill.as_deref(),
        Some("Downloading 9.0.0…")
    );
    pump(&app);
    assert!(app.update_label().unwrap().pill.is_none());
    assert_eq!(
        present(&app, |dialog| {
            assert_eq!(dialog.title.as_str(), "Could not install the update");
            assert!(dialog.detail.contains("checksum"));
            assert_eq!(dialog.buttons[0].as_str(), "OK");
            0
        }),
        Some(None)
    );
    assert!(present(&app, |_| panic!("repeated failure dialog")).is_none());
}

#[test]
fn manual_update_completion_and_recovery_have_localized_acknowledgments() {
    let data = tempfile::tempdir().unwrap();
    let mut app = fixture(data.path(), true);
    let language = app.workspace.translations.resolve("zh-Hans-CN").unwrap();
    app.workspace.translations.select(language);
    for (fixture, title) in [
        (
            Ok(None),
            format!("Velocity {} 已是最新版本。", updates::VERSION),
        ),
        (Err(Reason::Network), "无法检查更新".into()),
    ] {
        update(&app, |u| u.fixture_checked(true, fixture));
        assert_eq!(
            app.update_label().unwrap().pill.as_deref(),
            Some("正在检查…")
        );
        pump(&app);
        assert_eq!(
            present(&app, |mut dialog| {
                dialog.localize(&app.workspace.translations);
                assert_eq!(dialog.title.as_str(), title);
                assert_eq!(dialog.buttons.len(), 1);
                if title == "无法检查更新" {
                    assert!(dialog.detail.contains("无法连接更新服务器"));
                }
                0
            }),
            Some(None)
        );
    }
    assert_eq!(
        present(&app, |mut dialog| {
            dialog.localize(&app.workspace.translations);
            assert_eq!(
                dialog.title.as_str(),
                "更新未完成。Velocity 已重新打开上一个版本。"
            );
            0
        }),
        Some(None)
    );
    assert!(present(&app, |_| panic!("repeated recovery dialog")).is_none());
}

#[test]
fn update_source_follows_language_in_auto_mode_and_honors_explicit_override() {
    let data = tempfile::tempdir().unwrap();
    let mut app = fixture(data.path(), false);
    assert_eq!(
        app.update_source(),
        vel_update::UpdateSource::Auto { prefer_cnb: false }
    );
    let zh = app.workspace.translations.resolve("zh-Hans").unwrap();
    app.workspace.translations.select(zh);
    assert_eq!(
        app.update_source(),
        vel_update::UpdateSource::Auto { prefer_cnb: true }
    );
    app.workspace
        .settings
        .set(Layer::User, "update_source", json!("github"));
    assert_eq!(app.update_source(), vel_update::UpdateSource::GitHub);
    app.workspace
        .settings
        .set(Layer::User, "update_source", json!("cnb"));
    assert_eq!(app.update_source(), vel_update::UpdateSource::Cnb);
}
