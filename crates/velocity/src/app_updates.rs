use super::*;
use crate::{
    panels::UpdateLabel,
    updates::{self, Notice, Prompt, PromptContext},
};
use vel_update::Reason;

impl App {
    pub(super) fn update_source(&self) -> vel_update::UpdateSource {
        let setting = self.workspace.global_string("update_source", "auto");
        let prefer_cnb = self
            .workspace
            .translations
            .matched_language()
            .as_str()
            .starts_with("zh");
        vel_update::UpdateSource::from_setting(setting, prefer_cnb)
    }

    pub(super) fn poll_updates(&mut self, window: &WindowHandle) -> bool {
        let automatic = self.workspace.global_bool("update_check", true);
        let source = self.update_source();
        let mut sessions = self.sessions.borrow_mut();
        let Some(updates) = sessions.updates.as_mut() else {
            return false;
        };
        updates.poll(automatic, source, Instant::now());
        let restart = updates.take_immediate();
        let changed = self.update_revision != updates.revision;
        self.update_revision = updates.revision;
        let pending = updates.pending_prompt(automatic).is_some();
        drop(sessions);
        if restart {
            window.request_app_quit();
        } else if pending && self.startup_done && !self.settings_window {
            window.request_idle_prompt();
        } else {
            self.update_prompt_quiet_since = None;
        }
        changed
    }

    /// Returns whether a dialog was shown, so later prompts can wait their turn.
    pub(super) fn show_pending_update_prompt(&mut self, window: &WindowHandle) -> bool {
        if !self.startup_done
            || self.options.mode != Mode::Interactive
            || self.settings_window
            || window.is_closed()
        {
            return false;
        }
        let automatic_enabled = self.workspace.global_bool("update_check", true);
        let (source, explicit_window) = {
            let sessions = self.sessions.borrow();
            let Some(updates) = sessions.updates.as_ref() else {
                return false;
            };
            let Some(source) = updates.pending_prompt(automatic_enabled) else {
                self.update_prompt_quiet_since = None;
                return false;
            };
            let explicit_window = source
                .explicit()
                .then(|| updates.explicit_window())
                .flatten()
                .filter(|id| {
                    sessions
                        .handles
                        .get(id)
                        .is_some_and(|handle| !handle.is_closed())
                });
            (source, explicit_window)
        };
        let native = window.prompt_activity();
        let now = Instant::now();
        let mut context = self.prompt_context(native, now);
        context.automatic_enabled = automatic_enabled;
        // If the initiating workbench closed, fall back to the key workbench.
        context.explicit_target =
            explicit_window.map_or(native.active && native.key, |id| id == self.session_id);
        if !source.explicit() && context.unobstructed() {
            let since = *self.update_prompt_quiet_since.get_or_insert(now);
            context.quiet_for = now.saturating_duration_since(
                native
                    .foreground_since
                    .map_or(since, |focus| focus.max(since)),
            );
        } else {
            self.update_prompt_quiet_since = None;
        }
        let result = present_update_prompt(
            &self.sessions,
            &self.workspace.translations,
            context,
            self.session_id,
            |dialog| dialog.show(&self.workspace.translations, window),
        );
        let Some(url) = result else {
            return false;
        };
        self.update_prompt_quiet_since = None;
        if let Some(url) = url {
            self.run_named(Some(window), "open_url", &json!({"url": url}));
        }
        window.request_frame();
        true
    }

    pub(super) fn prompt_context(
        &self,
        native: vel_platform::PromptActivity,
        now: Instant,
    ) -> PromptContext {
        let editor = self.workspace.editor();
        PromptContext {
            active: native.active,
            key: native.key,
            visible: native.visible,
            settings: self.settings_window,
            ime: native.ime,
            mouse: native.mouse,
            dragging_tab: self.sessions.borrow().tab_drag.is_some(),
            overlay: self.panels.overlay.is_some()
                || editor.completion.visible()
                || editor
                    .html
                    .borrow()
                    .popup
                    .as_ref()
                    .is_some_and(|popup| popup.visible),
            modal: native.modal,
            since_input: native
                .last_input
                .map(|at| now.saturating_duration_since(at)),
            ..PromptContext::default()
        }
    }

    pub(super) fn updating_on_quit(&self) -> bool {
        self.sessions
            .borrow()
            .updates
            .as_ref()
            .is_some_and(updates::Updates::preparing_quit)
    }

    pub(super) fn cancel_update_restart(&self) {
        if let Some(updates) = self.sessions.borrow_mut().updates.as_mut() {
            updates.cancel_restart();
        }
    }

    pub(super) fn update_starting(&self) -> bool {
        self.sessions
            .borrow()
            .updates
            .as_ref()
            .is_some_and(updates::Updates::awaiting_startup)
    }

    pub(super) fn update_label(&self) -> Option<UpdateLabel> {
        let sessions = self.sessions.borrow();
        let updates = sessions.updates.as_ref()?;
        let notice = updates.notice.as_ref()?;
        let label = match notice {
            Notice::Checking => UiText::tr("Checking for Velocity updates…"),
            Notice::Current => UiText::tr("Velocity is up to date."),
            Notice::Available(offer, Ok(_)) => UiText::tr_fmt(
                "Velocity {version} is available — Update Actions…",
                [("version", offer.version.to_string())],
            ),
            Notice::Available(offer, Err(reason)) => match reason {
                Reason::NotWritable => UiText::tr_fmt(
                    "Velocity {version} is available. The install folder is not writable.",
                    [("version", offer.version.to_string())],
                ),
                _ => UiText::tr_fmt(
                    "Velocity {version} is available for manual installation.",
                    [("version", offer.version.to_string())],
                ),
            },
            Notice::Downloading(offer) => UiText::tr_fmt(
                "Downloading and verifying Velocity {version}…",
                [("version", offer.version.to_string())],
            ),
            Notice::Ready(offer) => UiText::tr_fmt(
                "Velocity {version} is ready to install on quit.",
                [("version", offer.version.to_string())],
            ),
            Notice::Recovered => recovery_text(),
            Notice::Error(reason, _) => update_reason(*reason),
        };
        let tr = &self.workspace.translations;
        let pill = match notice {
            Notice::Checking => Some(UiText::tr("Checking…")),
            Notice::Available(offer, _) => Some(available_pill(&offer.version.to_string())),
            Notice::Downloading(offer) => Some(UiText::tr_fmt(
                "Downloading {version}…",
                [("version", offer.version.to_string())],
            )),
            Notice::Ready(offer) => Some(UiText::tr_fmt(
                "Restart to update {version}",
                [("version", offer.version.to_string())],
            )),
            _ => None,
        };
        Some(UpdateLabel {
            banner: localized(tr, label),
            pill: pill.map(|text| localized(tr, text)),
            actionable: !updates.user_actions_busy() && notice.actions("later"),
        })
    }

    pub(super) fn open_update_actions(&self, window: &WindowHandle) -> bool {
        let entries = {
            let sessions = self.sessions.borrow();
            let Some(notice) = sessions
                .updates
                .as_ref()
                .filter(|updates| !updates.user_actions_busy())
                .and_then(|updates| updates.notice.as_ref())
            else {
                return false;
            };
            updates::menu(&self.workspace.translations, Some(notice))
        };
        window.show_context_menu(&entries)
    }

    pub(super) fn update_command_enabled(&self, name: &str, args: &Value) -> Option<bool> {
        if !matches!(name, updates::CHECK | updates::ACTION) {
            return None;
        }
        let sessions = self.sessions.borrow();
        let updates = sessions
            .updates
            .as_ref()
            .filter(|updates| !updates.user_actions_busy());
        Some(updates.is_some_and(|updates| {
            name == updates::CHECK
                || updates.notice.as_ref().is_some_and(|notice| {
                    args["action"]
                        .as_str()
                        .is_some_and(|action| notice.actions(action))
                })
        }))
    }

    pub(super) fn update_ui_command(
        &mut self,
        window: &WindowHandle,
        name: &str,
        args: &str,
    ) -> bool {
        if !matches!(name, updates::CHECK | updates::ACTION) {
            return false;
        }
        let args = serde_json::from_str::<Value>(args).unwrap_or_default();
        if self.update_command_enabled(name, &args) != Some(true) {
            return true;
        }
        if self.settings_window {
            self.forward_from_settings(Some(window), name, &args);
            return true;
        }
        if window.is_closed() && name == updates::CHECK {
            self.on_reopen(window);
        }
        let source = self.update_source();
        let mut notes = None;
        if let Some(updates) = self.sessions.borrow_mut().updates.as_mut() {
            if name == updates::CHECK {
                updates.check_from(self.session_id, source);
            } else {
                match args["action"].as_str().unwrap_or_default() {
                    "restart" => updates.restart_from(self.session_id),
                    "on_quit" => updates.stage(false),
                    "notes" => {
                        notes = Some(updates.notice.as_ref().and_then(Notice::offer).map_or_else(
                            || source.primary().releases_url().into(),
                            vel_update::Offer::notes,
                        ))
                    }
                    "later" => updates.later(),
                    "skip" => updates.skip(),
                    _ => (),
                }
            }
        }
        if let Some(url) = notes {
            self.run_named(Some(window), "open_url", &json!({"url": url}));
        }
        window.request_frame();
        true
    }
}

type SharedSessions = std::rc::Rc<std::cell::RefCell<crate::session::Sessions>>;

/// The presenter can enter another event loop. The claim, not a live borrow,
/// protects the result while the alert is open.
fn present_update_prompt(
    sessions: &SharedSessions,
    tr: &vel_i18n::Translator,
    context: PromptContext,
    window: u64,
    present: impl FnOnce(Dialog) -> usize,
) -> Option<Option<String>> {
    let prompt = sessions
        .borrow_mut()
        .updates
        .as_mut()?
        .claim_prompt(context)?;
    let choice = present(update_dialog(&prompt, tr));
    Some(
        sessions
            .borrow_mut()
            .updates
            .as_mut()?
            .finish_prompt(prompt, choice, window),
    )
}

pub(super) fn available_pill(version: &str) -> UiText {
    UiText::tr_fmt("↑ {version}", [("version", version.into())])
}

fn localized(tr: &vel_i18n::Translator, mut text: UiText) -> String {
    text.refresh(tr);
    text.to_string()
}

fn recovery_text() -> UiText {
    UiText::tr("The update did not finish. Velocity reopened the previous version.")
}

fn update_reason(reason: Reason) -> UiText {
    UiText::tr(match reason {
        Reason::Network => "Could not reach the update server to check or download the update.",
        Reason::Release => "The update server returned invalid Velocity release information.",
        Reason::MissingSignature => "Update blocked: the release signature is missing.",
        Reason::SigningKey => "Update blocked: this build has no update verification key.",
        Reason::Signature => "Update blocked: the release signature could not be verified.",
        Reason::Checksum => "Update blocked: the download checksum could not be verified.",
        Reason::NotWritable => "Update blocked: the install folder is not writable.",
        Reason::ManualInstall => "Install this Velocity update manually from the release page.",
        Reason::Staging => "The update could not be staged or verified.",
        Reason::State => "Velocity could not save or read its update state.",
    })
}

fn update_dialog(prompt: &Prompt, tr: &vel_i18n::Translator) -> Dialog {
    let ok = || [UiText::tr("OK")];
    match prompt {
        Prompt::Available(offer, blocked) => {
            let current = [("current", updates::VERSION.into())];
            let (mut detail, primary) = if let Some(reason) = blocked {
                let reason = localized(tr, update_reason(*reason));
                (
                    UiText::tr_fmt("You have {current}.", current)
                        .with_raw_suffix(&format!("\n\n{reason}")),
                    UiText::tr("Open Release Page"),
                )
            } else {
                (
                    UiText::tr_fmt(
                        "You have {current}. Velocity downloads the update, verifies its signature and restarts; your windows and unsaved changes come back.",
                        current,
                    ),
                    UiText::tr("Update and Restart"),
                )
            };
            if !offer.summary.bullets.is_empty() {
                let mut summary = format!("\n\n{}", localized(tr, UiText::tr("What's new")));
                for bullet in &offer.summary.bullets {
                    summary.push_str("\n• ");
                    summary.push_str(bullet);
                }
                if offer.summary.remaining > 0 {
                    summary.push('\n');
                    summary.push_str(&localized(
                        tr,
                        UiText::tr_fmt(
                            "and {count} more",
                            [("count", offer.summary.remaining.to_string())],
                        ),
                    ));
                }
                detail = detail.with_raw_suffix(&summary);
            }
            Dialog::new(
                UiText::tr_fmt(
                    "Velocity {version} is available",
                    [("version", offer.version.to_string())],
                ),
                detail,
                [
                    primary,
                    UiText::tr("Later"),
                    UiText::tr("Skip This Version"),
                ],
            )
            .with_cancel(1)
        }
        Prompt::Current => Dialog::new(
            UiText::tr_fmt(
                "Velocity {current} is the latest version.",
                [("current", updates::VERSION.into())],
            ),
            "",
            ok(),
        ),
        Prompt::CheckFailed(reason) => Dialog::new(
            UiText::tr("Could not check for updates"),
            update_reason(*reason),
            ok(),
        ),
        Prompt::InstallFailed(reason) => Dialog::new(
            UiText::tr("Could not install the update"),
            update_reason(*reason),
            ok(),
        ),
        Prompt::Recovered => Dialog::new(recovery_text(), "", ok()),
    }
}

#[cfg(test)]
#[path = "app_updates_tests.rs"]
mod tests;
