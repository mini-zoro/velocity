use super::*;
use crate::{
    problems::{
        self, Action, FileFailure, Key, Level, OpenBatch, Operation, Problem, RestoreFailure,
    },
    updates::PromptContext,
};
use std::collections::BTreeMap;
use vel_config::resources::SettingsDiagnostic;

impl App {
    fn publish_problem(&mut self, key: Key, problem: Problem, insert: bool) {
        if insert {
            self.sessions
                .borrow_mut()
                .problems
                .record(key, problem.clone());
        }
        self.show_problem_text(problem.text, problem.level);
    }

    fn show_problem_text(&mut self, mut text: UiText, level: Level) {
        text.refresh(&self.workspace.translations);
        self.panels.note_console(&self.workspace, &text);
        self.panels.set_status(text, level, Instant::now());
    }

    pub(super) fn show_settings_warnings(&mut self, diagnostics: Vec<SettingsDiagnostic>) {
        for diagnostic in diagnostics {
            self.show_problem_text(invalid_settings_text(&diagnostic), Level::Warning);
        }
    }

    pub(super) fn publish_problem_sources(&mut self) {
        if let Some(diagnostics) = self.workspace.settings_diagnostics.take() {
            let current: BTreeMap<_, _> = diagnostics
                .iter()
                .map(|diagnostic| {
                    let path = diagnostic
                        .path
                        .canonicalize()
                        .unwrap_or_else(|_| diagnostic.path.clone());
                    (path, diagnostic)
                })
                .collect();
            {
                // All windows share the problem, but only the writer gets the transient text.
                let mut sessions = self.sessions.borrow_mut();
                let problems = &mut sessions.problems;
                let previous = std::mem::replace(
                    &mut problems.settings,
                    current
                        .iter()
                        .map(|(path, diagnostic)| (path.clone(), diagnostic.reason.clone()))
                        .collect(),
                );
                for path in previous.keys().filter(|path| !current.contains_key(*path)) {
                    problems.resolve(&Key::Settings(path.clone()));
                }
                for (path, diagnostic) in current {
                    if previous.get(&path) == Some(&diagnostic.reason) {
                        continue;
                    }
                    let position = diagnostic.reason.split_once(':').and_then(|(line, tail)| {
                        let (col, _) = tail.split_once(':')?;
                        Some((line.parse::<usize>().ok()?, col.parse::<usize>().ok()?))
                    });
                    let (line, column) = position.unwrap_or((1, 1));
                    problems.record(
                        Key::Settings(path.clone()),
                        Problem {
                            level: Level::Warning,
                            text: invalid_settings_text(diagnostic),
                            action: Action::Open(path, line.max(1), column.max(1)),
                        },
                    );
                }
            }
            let routed = self.workspace.settings_reports.take_invalid(diagnostics);
            self.show_settings_warnings(routed);
        }
        for failure in std::mem::take(&mut self.workspace.startup_open_failures) {
            self.publish_problem(
                Key::StartupOpen(failure.path.clone()),
                Problem {
                    level: Level::Warning,
                    text: UiText::compose(
                        "Could not open “{name}”: {reason}",
                        [
                            ("name", failure.path.display().to_string().into()),
                            ("reason", file_reason(&failure.reason, true)),
                        ],
                    ),
                    action: Action::Console,
                },
                true,
            );
        }
        for (sheet, failure) in std::mem::take(&mut self.workspace.load_failures) {
            let mut requested = false;
            for batch in &mut self.pending_opens {
                if batch.waiting.remove(&sheet) {
                    batch.failed.push(failure.clone());
                    requested = true;
                }
            }
            if requested {
                continue;
            }
            let path = failure.path;
            self.problem_paths.insert(path.clone());
            let insert = self
                .sessions
                .borrow_mut()
                .problems
                .observe_reload(&path, self.session_id);
            self.publish_problem(
                Key::Reload(path.clone()),
                Problem {
                    level: Level::Warning,
                    text: UiText::tr_fmt(
                        "“{name}” could not be read from disk; the tab is read-only.",
                        [("name", problems::filename(&path))],
                    ),
                    action: Action::Console,
                },
                insert,
            );
            self.panels.note_console(
                &self.workspace,
                &vel_fileio::regular::error(&path, failure.reason),
            );
        }
        if !self.pending_opens.is_empty() {
            let jobs = std::mem::take(&mut self.pending_opens);
            for mut batch in jobs {
                batch.waiting.retain(|&sheet| {
                    self.workspace.sheet_index(sheet).is_some_and(|index| {
                        let tab = &self.workspace.tabs[index];
                        !tab.external_load
                            && (tab.loading.is_some() || tab.binary_loading.is_some())
                    })
                });
                let _ = self.user_open_batch(batch);
            }
        }
        if !self.problem_paths.is_empty() {
            self.problem_paths.retain(|path| {
                let remains = self
                    .workspace
                    .tabs
                    .iter()
                    .any(|tab| tab.path.as_ref() == Some(path) && tab.load_failed);
                if !remains {
                    self.sessions
                        .borrow_mut()
                        .problems
                        .resolve_reload(path, self.session_id);
                }
                remains
            });
        }
        for report in std::mem::take(&mut self.workspace.restore_failures) {
            self.publish_problem(
                Key::SessionRestore,
                Problem {
                    level: Level::Warning,
                    text: restore_detail(&report),
                    action: report
                        .backup
                        .as_ref()
                        .map_or(Action::Console, |path| Action::Reveal(path.clone())),
                },
                true,
            );
            self.sessions.borrow_mut().problems.restore_prompt = Some(report);
        }
    }

    pub(super) fn retire_problem_paths(&mut self) {
        let mut sessions = self.sessions.borrow_mut();
        for path in std::mem::take(&mut self.problem_paths) {
            sessions.problems.resolve_reload(&path, self.session_id);
        }
    }

    pub(super) fn session_save_problem(&mut self, reason: &str, can_prompt: bool) {
        let insert = {
            let mut sessions = self.sessions.borrow_mut();
            let problems = &mut sessions.problems;
            problems.session_failed(reason, can_prompt)
                || problems.active.contains_key(&Key::SessionSave)
        };
        self.publish_problem(
            Key::SessionSave,
            Problem {
                level: Level::Error,
                text: UiText::tr_fmt("Session save failed: {detail}", [("detail", reason.into())]),
                action: Action::Console,
            },
            insert,
        );
        let _ = self
            .reporter
            .emit(json!({"kind":"session_error","message":self.panels.message.as_str()}));
    }

    pub(super) fn queue_file_problem(&mut self, operation: Operation) {
        if self.options.mode == Mode::Interactive {
            self.sessions
                .borrow_mut()
                .problems
                .actions
                .push_back((self.session_id, operation));
        }
    }

    pub(super) fn user_open_failures(&mut self, failures: Vec<FileFailure>) -> Result<(), String> {
        self.user_open_batch(OpenBatch {
            failed: failures,
            ..Default::default()
        })
    }

    pub(super) fn user_open_batch(&mut self, batch: OpenBatch) -> Result<(), String> {
        if self.cli_command_running || self.options.mode != Mode::Interactive {
            return if batch.failed.is_empty() {
                Ok(())
            } else {
                Err(batch
                    .failed
                    .iter()
                    .map(FileFailure::diagnostic)
                    .collect::<Vec<_>>()
                    .join("\n"))
            };
        }
        if !batch.waiting.is_empty() {
            self.pending_opens.push(batch);
        } else if !batch.failed.is_empty() {
            self.queue_file_problem(Operation::Open(batch.failed));
        }
        Ok(())
    }

    pub(super) fn report_native_open_failure(&mut self, paths: &[PathBuf], reason: &str) {
        let failures = paths
            .iter()
            .map(|path| FileFailure::new(path.clone(), reason))
            .collect();
        let _ = self.user_open_failures(failures);
    }

    pub(super) fn flush_sidebar_open_result(&mut self) -> Result<(), String> {
        if let Some(batch) = self.workspace.sidebar_open_result.take() {
            self.user_open_batch(batch)?;
        }
        Ok(())
    }

    pub(super) fn sync_problem_indicator(&mut self) -> bool {
        // A passive startup open may have failed before creating any sheet.
        // Resolve that record when any workbench successfully opens the path.
        let resolved = {
            let sessions = self.sessions.borrow();
            sessions
                .problems
                .active
                .keys()
                .filter_map(|key| {
                    let Key::StartupOpen(path) = key else {
                        return None;
                    };
                    self.workspace
                        .tabs
                        .iter()
                        .any(|tab| {
                            !tab.load_failed
                                && tab.loading.is_none()
                                && tab.binary_loading.is_none()
                                && tab
                                    .path
                                    .as_ref()
                                    .is_some_and(|opened| vel_config::paths::equal(opened, path))
                        })
                        .then(|| key.clone())
                })
                .collect::<Vec<_>>()
        };
        if !resolved.is_empty() {
            let mut sessions = self.sessions.borrow_mut();
            for key in resolved {
                sessions.problems.resolve(&key);
            }
        }
        let sessions = self.sessions.borrow();
        let problems = &sessions.problems;
        if self.problems_revision == problems.revision {
            return false;
        }
        self.problems_revision = problems.revision;
        self.panels.problem_notice = problems
            .active
            .values()
            .map(|p| p.level)
            .max()
            .map(|level| {
                let mut label =
                    UiText::tr_fmt("⚠ {count}", [("count", problems.active.len().to_string())]);
                label.refresh(&self.workspace.translations);
                (label, level)
            });
        true
    }

    fn problem_menu(&self) -> Vec<MenuEntry> {
        let tr = &self.workspace.translations;
        let sessions = self.sessions.borrow();
        let mut entries = Vec::new();
        for (index, problem) in sessions.problems.active.values().enumerate() {
            let caption = localized(tr, problem.text.clone());
            let caption = caption.lines().next().unwrap_or_default();
            let mut text: String = caption.chars().take(95).collect();
            if text.len() < caption.len() {
                text.push('…');
            }
            let action = match &problem.action {
                Action::Open(path, _, _) => {
                    UiText::tr_fmt("Open {file}", [("file", problems::filename(path))])
                }
                Action::Reveal(_) if cfg!(windows) => {
                    UiText::tr("Reveal Session Backup in Explorer")
                }
                Action::Reveal(_) if cfg!(target_os = "macos") => {
                    UiText::tr("Reveal Session Backup in Finder")
                }
                Action::Reveal(_) => UiText::tr("Reveal Session Backup in File Manager"),
                Action::Console => UiText::tr("Show Console"),
            };
            entries.push(MenuEntry {
                caption: text,
                children: vec![
                    MenuEntry {
                        caption: localized(tr, action),
                        command: Some("active_problem_action".into()),
                        args: json!({"index": index, "revision": sessions.problems.revision})
                            .to_string(),
                        ..Default::default()
                    },
                    MenuEntry {
                        caption: localized(tr, UiText::tr("Dismiss")),
                        command: Some("dismiss_active_problem".into()),
                        args: json!({"index": index, "revision": sessions.problems.revision})
                            .to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            });
        }
        if !entries.is_empty() {
            entries.push(MenuEntry {
                caption: "-".into(),
                ..Default::default()
            });
            entries.push(MenuEntry {
                caption: localized(tr, UiText::tr("Dismiss All")),
                command: Some("dismiss_active_problems".into()),
                args: "{}".into(),
                ..Default::default()
            });
        }
        entries
    }

    pub(super) fn open_problem_menu(&self, window: &WindowHandle) -> bool {
        let entries = self.problem_menu();
        !entries.is_empty() && window.show_context_menu(&entries)
    }

    pub(super) fn problem_command(
        &mut self,
        window: Option<&WindowHandle>,
        name: &str,
        args: &Value,
    ) -> Option<Result<(), String>> {
        match name {
            "dismiss_active_problems" => {
                self.sessions.borrow_mut().problems.dismiss_all();
                self.sync_problem_indicator();
                Some(Ok(()))
            }
            "active_problem_action" | "dismiss_active_problem" => {
                let entry = {
                    let sessions = self.sessions.borrow();
                    let problems = &sessions.problems;
                    args["revision"]
                        .as_u64()
                        .filter(|&revision| revision == problems.revision)
                        .and_then(|_| args["index"].as_u64())
                        .and_then(|index| problems.active.iter().nth(index as usize))
                        .map(|(key, problem)| (key.clone(), problem.clone()))
                };
                Some(entry.map_or(Ok(()), |(key, problem)| {
                    if name == "dismiss_active_problem" {
                        self.sessions.borrow_mut().problems.resolve(&key);
                        self.sync_problem_indicator();
                        return Ok(());
                    }
                    if problem.action == Action::Console {
                        let message = localized(&self.workspace.translations, problem.text);
                        self.panels.note_console(&self.workspace, &message);
                    }
                    self.apply_problem_action(window, problem.action)
                }))
            }
            _ => None,
        }
    }

    fn apply_problem_action(
        &mut self,
        window: Option<&WindowHandle>,
        action: Action,
    ) -> Result<(), String> {
        match action {
            Action::Console => {
                if !self.panels.console_visible() {
                    self.panels.toggle_console(&mut self.workspace);
                }
            }
            Action::Reveal(path) => {
                if let Some(window) = window {
                    window.reveal_file(&path)?;
                }
            }
            Action::Open(path, line, column) => {
                let location = crate::cli::FileLocation {
                    path: path.clone(),
                    line,
                    column,
                };
                match self.workspace.open(location.clone()) {
                    Ok(()) => {
                        self.workspace.tabs[self.workspace.active].goto(&location);
                        let mut batch = OpenBatch::default();
                        batch.note_load(&self.workspace);
                        self.user_open_batch(batch)?;
                    }
                    Err(reason) => self.user_open_failures(vec![FileFailure::new(path, reason)])?,
                }
            }
        }
        Ok(())
    }

    fn has_conflict(&self) -> bool {
        self.workspace.external_pending
            && self.workspace.tabs.iter().any(|tab| tab.external.is_some())
    }

    pub(super) fn sync_conflict_presence(&mut self) {
        let pending = self.has_conflict();
        if pending != self.reported_conflict {
            self.reported_conflict = pending;
            let mut sessions = self.sessions.borrow_mut();
            if pending {
                sessions.problems.conflicts.insert(self.session_id);
            } else {
                sessions.problems.conflicts.remove(&self.session_id);
            }
        }
    }

    pub(super) fn conflicts_precede_update(&self) -> bool {
        !self.sessions.borrow().problems.conflicts.is_empty()
    }

    fn prompt_pending(&self) -> bool {
        let sessions = self.sessions.borrow();
        let problems = &sessions.problems;
        !problems.ending
            && (self.has_conflict()
                || problems.session_prompt.is_some()
                || problems.restore_prompt.is_some()
                || !problems.actions.is_empty())
    }

    pub(super) fn poll_problem_ui(&mut self, window: &WindowHandle) -> bool {
        let changed = self.sync_problem_indicator();
        if self.startup_done && !self.settings_window && self.prompt_pending() {
            window.request_idle_prompt();
        }
        changed
    }

    // Return true when the update hook must not run this turn. An owned conflict
    // precedes an update, even on the first idle poll while still quieting down.
    pub(super) fn show_pending_problem_prompt(&mut self, window: &WindowHandle) -> bool {
        if !self.startup_done
            || self.settings_window
            || self.options.mode != Mode::Interactive
            || window.is_closed()
            || !self.prompt_pending()
        {
            self.problem_quiet_since = None;
            return false;
        }
        let now = Instant::now();
        let native = window.prompt_activity();
        let mut context = self.prompt_context(native, now);
        if context.unobstructed() {
            let since = *self.problem_quiet_since.get_or_insert(now);
            context.quiet_for = now.saturating_duration_since(
                native
                    .foreground_since
                    .map_or(since, |focus| focus.max(since)),
            );
        } else {
            self.problem_quiet_since = None;
        }
        let tr = self.workspace.translations.clone();
        let result = self.present_problem_prompt(context, |dialog| {
            if cfg!(test) {
                0
            } else {
                dialog.show(&tr, window)
            }
        });
        if let Some(action) = result.action
            && let Err(error) = self.apply_problem_action(Some(window), action)
        {
            self.named_error(Some(window), &error);
        }
        if result.shown {
            window.request_frame();
        }
        result.shown
    }

    fn present_problem_prompt(
        &mut self,
        context: PromptContext,
        present: impl FnOnce(Dialog) -> usize,
    ) -> Presented {
        if !self.startup_done
            || self.settings_window
            || self.options.mode != Mode::Interactive
            || !context.workbench_ready()
        {
            return Presented::default();
        }
        enum Prompt {
            Operation(Operation),
            Conflict(Vec<Conflict>),
            Restore(RestoreFailure),
            Session(String),
        }
        let prompt = {
            let mut sessions = self.sessions.borrow_mut();
            if sessions.problems.ending {
                return Presented::default();
            }
            let user = if context.manual_ready() {
                let index = sessions
                    .problems
                    .actions
                    .iter()
                    .position(|(id, _)| *id == self.session_id || !sessions.is_live(*id));
                index
                    .and_then(|i| sessions.problems.actions.remove(i))
                    .map(|(_, op)| Prompt::Operation(op))
            } else {
                None
            };
            if let Some(user) = user {
                user
            } else if !context.idle_ready() {
                return Presented::default();
            } else if self.has_conflict() {
                Prompt::Conflict(
                    self.workspace
                        .tabs
                        .iter()
                        .filter_map(|tab| {
                            Some(Conflict {
                                sheet: tab.sheet,
                                disk: tab.external.as_ref()?.disk_content,
                                name: tab.path.as_ref().map_or_else(
                                    || tab.ui_name(&self.workspace.ui),
                                    |path| path.display().to_string(),
                                ),
                            })
                        })
                        .collect(),
                )
            } else if let Some(restore) = sessions.problems.restore_prompt.take() {
                Prompt::Restore(restore)
            } else if let Some(reason) = sessions.problems.session_prompt.take() {
                Prompt::Session(reason)
            } else {
                return Presented::default();
            }
        };
        let tr = &self.workspace.translations;
        let mut action = None;
        match prompt {
            Prompt::Operation(op) => {
                present(operation_dialog(op, tr));
            }
            Prompt::Conflict(conflicts) => {
                let detail = if conflicts.len() == 1 {
                    UiText::tr_fmt(
                        "{name} has unsaved edits. Reloading discards them.",
                        [("name", conflicts[0].name.clone())],
                    )
                } else {
                    UiText::tr_fmt(
                        "These files have unsaved edits. Reloading discards them:\n{files}",
                        [(
                            "files",
                            conflicts
                                .iter()
                                .map(|conflict| conflict.name.as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )],
                    )
                };
                let reload = present(Dialog::new(
                    UiText::tr("File changed on disk"),
                    detail,
                    [UiText::tr("Keep Edits"), UiText::tr("Reload")],
                )) == 1;
                for conflict in conflicts {
                    if let Some(index) = self.workspace.sheet_index(conflict.sheet)
                        && self.workspace.tabs[index]
                            .external
                            .as_ref()
                            .is_some_and(|loaded| loaded.disk_content == conflict.disk)
                    {
                        self.workspace.reload_external(index, reload);
                    }
                }
                self.sync_conflict_presence();
            }
            Prompt::Restore(report) => {
                let mut buttons = vec![UiText::tr("OK")];
                if report.backup.is_ok() {
                    buttons.insert(0, reveal_backup_label());
                }
                let choice = present(Dialog::new(
                    UiText::tr("Session Recovery"),
                    restore_detail(&report),
                    buttons,
                ));
                if choice == 0
                    && let Ok(path) = report.backup
                {
                    action = Some(Action::Reveal(path));
                }
            }
            Prompt::Session(reason) => {
                let choice = present(Dialog::new(
                    UiText::tr("Velocity can't save your session"),
                    UiText::tr_fmt(
                        "{reason}\n\nHot Exit cannot protect unsaved changes until this is fixed. Save your files manually.",
                        [("reason", reason)],
                    ),
                    [UiText::tr("OK"), UiText::tr("Show Console")],
                ));
                if choice == 1 {
                    action = Some(Action::Console);
                }
            }
        }
        self.problem_quiet_since = None;
        Presented {
            shown: true,
            action,
        }
    }
}

#[derive(Default)]
struct Presented {
    shown: bool,
    action: Option<Action>,
}

struct Conflict {
    sheet: u64,
    disk: Option<vel_fileio::ContentIdentity>,
    name: String,
}

fn localized(tr: &vel_i18n::Translator, mut text: UiText) -> String {
    text.refresh(tr);
    text.to_string()
}

fn reveal_backup_label() -> UiText {
    if cfg!(windows) {
        UiText::tr("Show Backup in Explorer")
    } else if cfg!(target_os = "macos") {
        UiText::tr("Show Backup in Finder")
    } else {
        UiText::tr("Show Backup in File Manager")
    }
}

fn restore_detail(report: &RestoreFailure) -> UiText {
    let reason = report.reason.clone();
    match &report.backup {
        Ok(path) => UiText::tr_fmt(
            "Session recovery: {reason}. Original session backed up at {path}",
            [("reason", reason), ("path", path.display().to_string())],
        ),
        Err(error) => UiText::tr_fmt(
            "Session recovery: {reason}. Could not save the backup: {detail}",
            [("reason", reason), ("detail", error.clone())],
        ),
    }
}

fn invalid_settings_text(diagnostic: &SettingsDiagnostic) -> UiText {
    UiText::tr_fmt(
        "Invalid settings: {detail}",
        [("detail", diagnostic.display())],
    )
}

fn file_reason(reason: &str, opening: bool) -> UiText {
    if opening && (reason.contains("Permission denied") || reason.contains("Access is denied")) {
        UiText::tr("You don't have permission to read it.")
    } else if opening
        && (reason.ends_with("only regular files can be used as documents")
            || reason.ends_with("only regular files and folders can be opened"))
    {
        UiText::tr("It is not a regular file.")
    } else {
        match reason {
            "document is read only" => UiText::tr("document is read only"),
            "binary/hex documents cannot be saved as text" => {
                UiText::tr("binary/hex documents cannot be saved as text")
            }
            _ => UiText::from(reason),
        }
    }
}

fn operation_dialog(operation: Operation, tr: &vel_i18n::Translator) -> Dialog {
    let (title, failures, next, opening) = match operation {
        Operation::Open(failures) => {
            let title = if failures.len() == 1 {
                UiText::tr_fmt(
                    "Could not open “{name}”",
                    [("name", problems::filename(&failures[0].path))],
                )
            } else {
                UiText::tr_fmt(
                    "Could not open {count} files",
                    [("count", failures.len().to_string())],
                )
            };
            (
                title,
                failures,
                UiText::tr("Check that each item is a readable file or folder, then try again."),
                true,
            )
        }
        Operation::Save(failure) => (
            UiText::tr_fmt(
                "Could not save “{name}”",
                [("name", problems::filename(&failure.path))],
            ),
            vec![failure],
            UiText::tr("Try Save As to save a copy in another location."),
            false,
        ),
        Operation::Delete(failures) => {
            let title = if failures.len() == 1 {
                UiText::tr_fmt(
                    "Could not move “{name}” to the Trash",
                    [("name", problems::filename(&failures[0].path))],
                )
            } else {
                UiText::tr_fmt(
                    "Could not move {count} items to the Trash",
                    [("count", failures.len().to_string())],
                )
            };
            (
                title,
                failures,
                UiText::tr("Check the permissions of these items and try again."),
                false,
            )
        }
    };
    let mut lines = failures
        .into_iter()
        .map(|failure| {
            localized(
                tr,
                UiText::compose(
                    "{path}: {reason}",
                    [
                        ("path", failure.path.display().to_string().into()),
                        ("reason", file_reason(&failure.reason, opening)),
                    ],
                ),
            )
        })
        .collect::<Vec<_>>();
    lines.push(String::new());
    lines.push(localized(tr, next));
    Dialog::new(title, lines.join("\n"), [UiText::tr("OK")])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::FileLocation;
    use std::fs;

    type SharedSessions = std::rc::Rc<std::cell::RefCell<crate::session::Sessions>>;

    fn sessions() -> SharedSessions {
        std::rc::Rc::new(std::cell::RefCell::new(crate::session::Sessions::new(None)))
    }

    fn fixture(workspace: Workspace, sessions: SharedSessions) -> App {
        let now = Instant::now();
        let options = Options::default();
        App::new(
            options.clone(),
            Clock::new(now, std::time::SystemTime::now()),
            Reporter::for_options(&options, now).unwrap(),
            workspace,
            Arc::new(AtomicBool::new(false)),
            sessions,
        )
    }

    fn app() -> App {
        fixture(
            Workspace::new(vel_text::Text::new(), None, None, false).unwrap(),
            sessions(),
        )
    }

    fn ready() -> PromptContext {
        PromptContext {
            active: true,
            key: true,
            visible: true,
            explicit_target: true,
            automatic_enabled: true,
            quiet_for: Duration::from_secs(3),
            since_input: Some(Duration::from_secs(3)),
            ..Default::default()
        }
    }

    #[test]
    fn status_problem_session_failure_episode_and_dismissal() {
        let mut app = app();
        app.startup_done = true;
        app.session_save_problem("disk full", true);
        app.session_save_problem("still full", true);
        assert!(app.sync_problem_indicator());
        assert_eq!(
            app.panels.problem_notice.as_ref().unwrap().0.as_str(),
            "⚠ 1"
        );
        assert_eq!(app.panels.problem_notice.as_ref().unwrap().1, Level::Error);
        assert!(
            app.panels
                .console_history()
                .iter()
                .any(|text| text.contains("disk full"))
        );
        let sessions = app.sessions.clone();
        assert!(
            app.present_problem_prompt(ready(), |dialog| {
                assert!(sessions.try_borrow_mut().is_ok());
                assert_eq!(dialog.title.as_str(), "Velocity can't save your session");
                assert!(dialog.detail.contains("disk full"));
                assert!(dialog.detail.contains("Hot Exit"));
                1
            })
            .action
                == Some(Action::Console)
        );

        app.run_named(None, "dismiss_active_problems", &json!({}));
        assert!(app.problem_menu().is_empty());
        assert!(app.panels.problem_notice.is_none());
        app.session_save_problem("unchanged episode", true);
        assert!(
            !app.present_problem_prompt(ready(), |_| panic!("duplicate"))
                .shown
        );
        assert!(sessions.borrow().problems.active.is_empty());
        sessions.borrow_mut().problems.session_saved();
        app.session_save_problem("failed again", true);
        assert!(
            app.present_problem_prompt(ready(), |dialog| {
                assert!(dialog.detail.contains("failed again"));
                0
            })
            .shown
        );
        sessions.borrow_mut().problems.session_saved();
        assert!(sessions.borrow().problems.active.is_empty());
        app.session_save_problem("logoff", false);
        assert!(
            !app.present_problem_prompt(ready(), |_| panic!("logoff prompt"))
                .shown
        );
    }

    #[test]
    fn session_writer_failure_then_completed_save_clears_the_problem() {
        let profile = tempfile::tempdir().unwrap();
        let sessions = std::rc::Rc::new(std::cell::RefCell::new(crate::session::Sessions::new(
            Some(profile.path()),
        )));
        let mut app = fixture(
            Workspace::new(vel_text::Text::new(), None, None, false).unwrap(),
            sessions.clone(),
        );
        let blocked = profile.path().join("Sessions");
        fs::write(&blocked, "not a directory").unwrap();
        app.checkpoint(false).unwrap();
        for expected in [true, false] {
            let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
            loop {
                app.poll_session_save_reports().unwrap();
                if sessions
                    .borrow()
                    .problems
                    .active
                    .contains_key(&Key::SessionSave)
                    == expected
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "session writer did not report completion"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            if expected {
                fs::remove_file(&blocked).unwrap();
                app.checkpoint(false).unwrap();
                assert!(
                    sessions
                        .borrow()
                        .problems
                        .active
                        .contains_key(&Key::SessionSave)
                );
            }
        }
        assert!(blocked.join("Session.sublime-session").is_file());
    }

    #[test]
    fn settings_problem_tracks_the_parsed_file_and_its_position() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile
            .path()
            .join("Packages/User/Preferences.sublime-settings");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\n \"tab_size\": ?\n}").unwrap();
        let path = path.canonicalize().unwrap();
        let mut app = fixture(
            Workspace::new_empty(Some(profile.path().into()), None, false).unwrap(),
            sessions(),
        );
        let key = Key::Settings(path.clone());
        let sessions = app.sessions.clone();
        assert!(matches!(
            &sessions.borrow().problems.active[&key].action,
            Action::Open(file, 2, _) if file == &path
        ));
        assert!(
            app.problem_menu()[0].children[0]
                .caption
                .contains("Preferences.sublime-settings")
        );
        app.panels.set_message("Copied");
        assert!(app.panels.message.contains("Invalid settings"));
        fs::write(&path, "{}").unwrap();
        app.workspace.request_resource_reload();
        let deadline = Instant::now() + Duration::from_secs(5);
        while sessions.borrow().problems.active.contains_key(&key) && Instant::now() < deadline {
            app.poll_workspace_model();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!sessions.borrow().problems.active.contains_key(&key));
    }

    #[test]
    fn reload_problem_resolves_on_success_or_tab_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("document.txt");
        fs::write(&path, "first").unwrap();
        let mut app = app();
        app.workspace
            .open(FileLocation::path_only(path.clone()))
            .unwrap();
        let key = Key::Reload(path.clone());
        let sessions = app.sessions.clone();
        for close in [false, true] {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            assert!(
                app.workspace
                    .apply_file_changes(vec![Ok(vec![path.clone()])])
            );
            app.publish_problem_sources();
            assert!(app.workspace.editor().read_only);
            assert_eq!(
                sessions.borrow().problems.active[&key].level,
                Level::Warning
            );
            if close {
                app.workspace.close(app.workspace.active).unwrap();
            } else {
                fs::remove_dir(&path).unwrap();
                fs::write(&path, "new contents on disk").unwrap();
                assert!(
                    app.workspace
                        .apply_file_changes(vec![Ok(vec![path.clone()])])
                );
                assert_eq!(
                    app.workspace.editor().text.to_string(),
                    "new contents on disk"
                );
            }
            app.publish_problem_sources();
            assert!(!sessions.borrow().problems.active.contains_key(&key));
        }
    }

    #[test]
    fn session_restore_problem_survives_language_notice_and_waits_for_first_window() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("session-backup");
        let mut workspace = Workspace::new(vel_text::Text::new(), None, None, false).unwrap();
        workspace.restore_failures.push(RestoreFailure {
            reason: "snapshot is damaged".into(),
            backup: Ok(backup.clone()),
        });
        workspace.ui_language_notice = Some("Unsupported language".into());
        let mut app = fixture(workspace, sessions());
        assert!(app.panels.message.contains("snapshot is damaged"));
        assert!(
            !app.present_problem_prompt(ready(), |_| panic!("first window not up"))
                .shown
        );
        app.startup_done = true;
        let result = app.present_problem_prompt(ready(), |dialog| {
            assert!(dialog.detail.contains(&backup.display().to_string()));
            assert_eq!(dialog.buttons[0].as_str(), reveal_backup_label().as_str());
            0
        });
        assert_eq!(result.action, Some(Action::Reveal(backup)));
        assert!(
            !app.present_problem_prompt(ready(), |_| panic!("repeated restore"))
                .shown
        );
    }

    fn conflict(app: &mut App, path: &Path) {
        fs::write(path, "base").unwrap();
        app.workspace
            .open(FileLocation::path_only(path.to_owned()))
            .unwrap();
        app.workspace.editor_mut().text_input(TextInput::Insert {
            text: "dirty".into(),
            replacement: None,
        });
        fs::write(path, "edited externally").unwrap();
        app.workspace
            .apply_file_changes(vec![Ok(vec![path.to_owned()])]);
        app.poll_workspace_model();
    }

    #[test]
    fn conflict_prompt_gates_groups_and_precedes_update_across_windows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut a = app();
        let mut b = fixture(
            Workspace::new(vel_text::Text::new(), None, None, false).unwrap(),
            a.sessions.clone(),
        );
        a.startup_done = true;
        b.startup_done = true;
        conflict(&mut a, &root.join("one.txt"));
        conflict(&mut a, &root.join("two.txt"));
        conflict(&mut b, &root.join("other.txt"));
        let mut updates = crate::updates::Updates::new(root, Instant::now(), None, false);
        updates.fixture_checked(true, Ok(None));
        updates.poll(false, vel_update::UpdateSource::default(), Instant::now());
        a.sessions.borrow_mut().updates = Some(updates);
        for blocked in [
            PromptContext {
                active: false,
                ..ready()
            },
            PromptContext {
                key: false,
                ..ready()
            },
            PromptContext {
                visible: false,
                ..ready()
            },
            PromptContext {
                modal: true,
                ..ready()
            },
            PromptContext {
                overlay: true,
                ..ready()
            },
            PromptContext {
                mouse: true,
                ..ready()
            },
            PromptContext {
                ime: true,
                ..ready()
            },
            PromptContext {
                since_input: Some(Duration::from_millis(100)),
                ..ready()
            },
        ] {
            assert!(
                !a.present_problem_prompt(blocked, |_| panic!("blocked"))
                    .shown
            );
            assert!(a.conflicts_precede_update());
        }
        let sessions = a.sessions.clone();
        assert!(
            a.present_problem_prompt(ready(), |dialog| {
                assert!(sessions.try_borrow_mut().is_ok());
                assert!(dialog.detail.contains("one.txt") && dialog.detail.contains("two.txt"));
                assert!(!dialog.detail.contains("other.txt"));
                assert_eq!(dialog.buttons[0].as_str(), "Keep Edits");
                0
            })
            .shown
        );
        assert!(
            a.conflicts_precede_update(),
            "another owner still has a conflict"
        );
        assert!(
            b.present_problem_prompt(ready(), |dialog| {
                assert!(dialog.detail.contains("other.txt"));
                1
            })
            .shown
        );
        assert_eq!(b.workspace.editor().text.to_string(), "edited externally");
        assert!(!b.conflicts_precede_update());
        assert!(
            sessions
                .borrow_mut()
                .updates
                .as_mut()
                .unwrap()
                .claim_prompt(ready())
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_failure_finder_batch_and_cli_wait_have_distinct_channels() {
        use std::{
            ffi::CString,
            io::Read,
            os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixStream},
        };
        let dir = tempfile::tempdir().unwrap();
        let denied = dir.path().join("denied.txt");
        let fifo = dir.path().join("fifo");
        fs::write(&denied, "x").unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o0)).unwrap();
        let is_denied = fs::File::open(&denied).is_err();
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: this is a NUL-terminated path in a private temp directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let paths = vec![denied.clone(), fifo];
        let mut a = app();
        let request = crate::open_requests::native_request(&paths).unwrap();
        a.accept_request(crate::instance::Incoming::local(request))
            .unwrap();
        assert!(
            !a.present_problem_prompt(ready(), |_| panic!("fresh workbench not yet up"))
                .shown
        );
        a.startup_done = true;
        let busy = PromptContext {
            quiet_for: Duration::ZERO,
            since_input: Some(Duration::ZERO),
            ..ready()
        };
        for blocked in [
            PromptContext { ime: true, ..busy },
            PromptContext {
                mouse: true,
                ..busy
            },
        ] {
            assert!(
                !a.present_problem_prompt(blocked, |_| panic!("unsafe input"))
                    .shown
            );
        }
        let result = a.present_problem_prompt(busy, |dialog| {
            if is_denied {
                assert_eq!(dialog.title.as_str(), "Could not open 2 files");
                assert!(dialog.detail.contains("denied.txt"));
                assert!(dialog.detail.contains("don't have permission"));
            }
            assert!(dialog.detail.contains("fifo"));
            assert!(dialog.detail.contains("not a regular file"));
            0
        });
        assert!(result.shown);
        assert!(
            !a.present_problem_prompt(busy, |_| panic!("duplicate"))
                .shown
        );
        let (stream, mut client) = UnixStream::pair().unwrap();
        let mut request = crate::instance::Request::new(&Options::default(), None).unwrap();
        request.wait = true;
        request.files = paths.into_iter().map(FileLocation::path_only).collect();
        a.accept_request(crate::instance::Incoming::confirmed_fixture(
            request,
            stream,
            Duration::from_secs(5),
        ))
        .unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(reply[0], 3);
        let detail = String::from_utf8_lossy(&reply[1..]);
        assert!(detail.contains("fifo"));
        assert_eq!(detail.contains("denied.txt"), is_denied);
        assert!(a.waiters.is_empty());
        assert!(
            !a.present_problem_prompt(busy, |_| panic!("CLI opened a dialog"))
                .shown
        );
    }
}
