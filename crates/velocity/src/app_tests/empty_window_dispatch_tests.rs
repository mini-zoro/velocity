use super::*;
use std::os::unix::net::{UnixListener, UnixStream};
fn app(workspace: Workspace, data: Option<&Path>) -> App {
    App::new(
        Options::default(),
        Clock::new(Instant::now(), std::time::SystemTime::now()),
        Reporter::for_options(&Options::default(), Instant::now()).unwrap(),
        workspace,
        Arc::new(AtomicBool::new(false)),
        std::rc::Rc::new(std::cell::RefCell::new(crate::session::Sessions::new(data))),
    )
}

mod window_commands {
    use super::*;

    #[test]
    fn empty_window_sidebar_omits_input_adapter_before_and_after_preview() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("preview.txt");
        std::fs::write(&file, "preview").unwrap();
        let mut workspace = Workspace::new(vel_text::Text::new(), None, None, false).unwrap();
        workspace.close(0).unwrap();
        let mut app = app(workspace, None);
        app.run_named(None, "toggle_side_bar", &json!({}));
        app.run_named(None, "toggle_show_open_files", &json!({}));
        for expected in [0, 1, 0] {
            match expected {
                1 => app
                    .workspace
                    .preview(crate::cli::FileLocation {
                        path: file.clone(),
                        line: 1,
                        column: 1,
                    })
                    .unwrap(),
                _ if !app.workspace.is_empty() => {
                    app.workspace.close(app.workspace.active).unwrap()
                }
                _ => {}
            }
            app.scene();
            assert_eq!(
                app.panels
                    .tree
                    .nodes
                    .values()
                    .filter(|node| node.visible && node.class == "open_file")
                    .count(),
                expected
            );
        }
    }
    #[test]
    fn empty_windows_disable_all_save_variants() {
        let mut workspace = Workspace::new(vel_text::Text::new(), None, None, false).unwrap();
        workspace.close(0).unwrap();
        let app = app(workspace, None);
        for command in [
            "save",
            "save_as",
            "prompt_save_as",
            "save_and_close",
            "save_encoding",
            "save_all",
        ] {
            assert!(!app.command_enabled(command, "{}"), "{command}");
        }
    }
    #[test]
    fn save_all_is_enabled_for_dirty_siblings_with_a_read_only_active_tab() {
        let mut workspace = Workspace::new(vel_text::Text::new(), None, None, false).unwrap();
        workspace
            .editor_mut()
            .run("insert", &json!({"characters":"dirty sibling"}))
            .unwrap();
        workspace.new_file().unwrap();
        workspace.editor_mut().read_only = true;
        let app = app(workspace, None);
        assert!(app.command_enabled("save_all", "{}"));
        assert!(!app.command_enabled("save", "{}"));
    }
}

mod cli_requests {
    use super::*;

    #[test]
    fn cli_batch_acknowledges_errors_and_keeps_all_later_successes() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.socket");
        let _socket = UnixListener::bind(&bad).unwrap();
        let good = dir.path().join("good.txt");
        std::fs::write(&good, "good").unwrap();
        let mut request = crate::instance::Request::new(&Options::default(), None).unwrap();
        request.files = [bad.clone(), good, bad]
            .into_iter()
            .map(|path| crate::cli::FileLocation {
                path,
                line: 1,
                column: 1,
            })
            .collect();
        let (stream, mut client) = UnixStream::pair().unwrap();
        let mut app = app(
            Workspace::new(vel_text::Text::new(), None, None, false).unwrap(),
            None,
        );
        app.accept_request(crate::instance::Incoming::fixture(request, stream))
            .unwrap();
        let mut ack = [0];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [1]);
        assert_eq!(app.workspace.editor().text.to_string(), "good");
        assert_eq!(app.panels.message.lines().count(), 2);
    }
    #[test]
    fn cli_project_switch_retains_dirty_untitled_window_and_publishes_both() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("new.sublime-project");
        std::fs::write(&project, "{}").unwrap();
        let mut workspace = Workspace::new(vel_text::Text::new(), None, None, false).unwrap();
        workspace
            .editor_mut()
            .run("insert", &json!({"characters":"recover this untitled"}))
            .unwrap();
        let mut app = app(workspace, Some(dir.path()));
        let options = Options {
            project: Some(project),
            ..Options::default()
        };
        let request = crate::instance::Request::new(&options, None).unwrap();
        app.accept_request(crate::instance::Incoming::local(request))
            .unwrap();
        app.checkpoint(false).unwrap();
        app.sessions.borrow().flush().unwrap();
        let live_session = vel_session::load(&dir.path().join("Sessions/Session.sublime-session"));
        assert_eq!(live_session.session.windows.len(), 1);
        let recovered = crate::session::Sessions::new_for_startup(Some(dir.path()));
        assert_eq!(recovered.restored.windows.len(), 2);
        assert!(recovered.restored.documents.iter().any(|d| {
            d.history
                .as_ref()
                .and_then(|h| h.current_text().ok())
                .is_some_and(|text| text == "recover this untitled")
        }));
    }
}
