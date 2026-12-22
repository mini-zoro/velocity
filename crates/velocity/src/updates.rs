//! One updater per interactive profile, shared by all native windows.
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant, SystemTime},
};
use vel_platform::MenuEntry;
use vel_update::{
    CHECK_INTERVAL, Client, Install, Offer, Outcome, Platform, Reason, Stage, State, UpdateSource,
};

pub(crate) const CHECK: &str = "check_for_updates";
pub(crate) const ACTIONS: &str = "update_actions";
pub(crate) const ACTION: &str = "update_action";
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

const PROMPT_IDLE: Duration = Duration::from_millis(1500);
const INPUT_IDLE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptSource {
    Automatic,
    Manual,
    InstallFailure,
    Recovered,
}

impl PromptSource {
    pub fn explicit(self) -> bool {
        matches!(self, Self::Manual | Self::InstallFailure)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PromptContext {
    pub automatic_enabled: bool,
    pub active: bool,
    pub key: bool,
    pub visible: bool,
    pub settings: bool,
    pub explicit_target: bool,
    pub ime: bool,
    pub mouse: bool,
    pub dragging_tab: bool,
    pub overlay: bool,
    pub modal: bool,
    pub quiet_for: Duration,
    pub since_input: Option<Duration>,
}

impl PromptContext {
    pub fn workbench_ready(self) -> bool {
        self.active && self.key && self.visible && !self.settings && !self.modal
    }

    pub fn unobstructed(self) -> bool {
        self.workbench_ready() && !self.ime && !self.mouse && !self.dragging_tab && !self.overlay
    }

    pub fn manual_ready(self) -> bool {
        !self.settings && !self.modal && !self.ime && !self.mouse
    }

    pub fn idle_ready(self) -> bool {
        self.unobstructed()
            && self.quiet_for >= INPUT_IDLE
            && self.since_input.is_none_or(|age| age >= INPUT_IDLE)
    }
}

fn prompt_allowed(source: PromptSource, context: PromptContext) -> bool {
    if !context.manual_ready() {
        return false;
    }
    if source.explicit() {
        return context.explicit_target;
    }
    context.automatic_enabled
        && context.unobstructed()
        && context.quiet_for >= PROMPT_IDLE
        && context.since_input.is_none_or(|age| age >= INPUT_IDLE)
}

#[derive(Debug)]
pub(crate) enum Prompt {
    Available(Offer, Option<Reason>),
    Current,
    CheckFailed(Reason),
    InstallFailed(Reason),
    Recovered,
}

#[derive(Debug)]
pub(crate) enum Notice {
    Checking,
    Current,
    Available(Offer, Result<Install, Reason>),
    Downloading(Offer),
    Ready(Offer),
    Recovered,
    Error(Reason, Option<Offer>),
}

impl Notice {
    pub fn actions(&self, action: &str) -> bool {
        match action {
            "restart" | "on_quit" => matches!(self, Self::Available(_, Ok(_)) | Self::Ready(_)),
            "notes" => self.offer().is_some() || matches!(self, Self::Error(..) | Self::Recovered),
            "skip" => matches!(self, Self::Available(..) | Self::Ready(_)),
            "later" => !matches!(self, Self::Checking | Self::Downloading(_)),
            _ => false,
        }
    }

    pub fn offer(&self) -> Option<&Offer> {
        match self {
            Self::Available(offer, _) | Self::Ready(offer) | Self::Error(_, Some(offer)) => {
                Some(offer)
            }
            _ => None,
        }
    }
}

pub(crate) fn menu(tr: &vel_i18n::Translator, notice: Option<&Notice>) -> Vec<MenuEntry> {
    [
        ("Restart to Update", "restart"),
        ("Install on Quit", "on_quit"),
        ("Release Notes", "notes"),
        ("Later", "later"),
        ("Skip This Version", "skip"),
    ]
    .into_iter()
    .filter(|(_, action)| notice.is_none_or(|notice| notice.actions(action)))
    .map(|(caption, action)| MenuEntry {
        caption: tr.tr(caption).into_owned(),
        command: Some(ACTION.into()),
        args: serde_json::json!({"action": action}).to_string(),
        ..Default::default()
    })
    .collect()
}

#[derive(Debug)]
enum Checked {
    NotDue,
    Current,
    Skipped,
    Available(Box<Notice>, PromptSource),
}

#[derive(Debug)]
enum Reply {
    Checked(Duration, Result<Checked, Reason>, bool),
    Staged(Offer, Result<Box<Stage>, Reason>, bool),
    Skipped(vel_update::Result<()>),
}

#[derive(Debug)]
pub(crate) struct Updates {
    data: PathBuf,
    next: Instant,
    worker: Option<Receiver<Reply>>,
    pub notice: Option<Notice>,
    armed: Option<(Offer, Box<Stage>)>,
    immediate: bool,
    apply_on_quit: bool,
    system_ending: bool,
    pub revision: u64,
    startup_ticket: Option<PathBuf>,
    startup_failed: bool,
    pending: Option<PromptSource>,
    recovery_pending: bool,
    prompt_claimed: bool,
    explicit_window: Option<u64>,
    stage_restart: bool,
    /// The first automatic check after launch ignores the persisted interval.
    first_check: bool,
    /// The launch check offers its prompt even when an earlier session dismissed it.
    launch_prompt: bool,
    /// The version already prompted in this session; later checks stay quiet for it.
    prompted_version: Option<String>,
    #[cfg(test)]
    stage_fixture: Option<Reason>,
}

impl Updates {
    pub fn new(
        data: PathBuf,
        launched: Instant,
        startup_ticket: Option<PathBuf>,
        recovered: bool,
    ) -> Self {
        Self {
            data,
            next: launched + Duration::from_secs(30),
            worker: None,
            notice: recovered.then_some(Notice::Recovered),
            armed: None,
            immediate: false,
            apply_on_quit: false,
            system_ending: false,
            revision: 0,
            startup_ticket,
            startup_failed: false,
            pending: None,
            recovery_pending: recovered,
            prompt_claimed: false,
            explicit_window: None,
            stage_restart: false,
            first_check: true,
            launch_prompt: true,
            prompted_version: None,
            #[cfg(test)]
            stage_fixture: None,
        }
    }

    fn set(&mut self, notice: Option<Notice>) {
        self.notice = notice;
        self.pending = None;
        self.revision = self.revision.wrapping_add(1);
    }

    fn show_result(&mut self, notice: Notice, source: PromptSource) {
        let offered = notice.offer().map(|offer| offer.version.to_string());
        let allow = match source {
            PromptSource::Automatic => {
                let launch = self.launch_prompt;
                self.launch_prompt = false;
                // Every session offers the launch prompt again. Later checks in
                // the same session speak up only for a version not yet shown.
                launch
                    || offered
                        .as_ref()
                        .is_some_and(|version| self.prompted_version.as_ref() != Some(version))
            }
            _ => true,
        };
        self.set(Some(notice));
        self.pending = allow.then_some(source);
    }

    pub fn pending_prompt(&self, automatic: bool) -> Option<PromptSource> {
        if self.worker_busy() {
            return None;
        }
        match self.pending {
            Some(source) if source.explicit() => Some(source),
            _ if !automatic => None,
            _ if self.recovery_pending => Some(PromptSource::Recovered),
            pending => pending,
        }
    }

    pub fn claim_prompt(&mut self, context: PromptContext) -> Option<Prompt> {
        let source = self.pending_prompt(context.automatic_enabled)?;
        if !prompt_allowed(source, context) {
            return None;
        }
        let prompt = match (source, &self.notice) {
            (PromptSource::Recovered, _) => {
                self.recovery_pending = false;
                Prompt::Recovered
            }
            (_, Some(Notice::Available(offer, install))) => {
                Prompt::Available(offer.clone(), install.as_ref().err().copied())
            }
            (_, Some(Notice::Ready(offer))) => Prompt::Available(offer.clone(), None),
            (PromptSource::Manual, Some(Notice::Current)) => Prompt::Current,
            (PromptSource::Manual, Some(Notice::Error(reason, _))) => Prompt::CheckFailed(*reason),
            (PromptSource::InstallFailure, Some(Notice::Error(reason, _))) => {
                Prompt::InstallFailed(*reason)
            }
            _ => return None,
        };
        if source == PromptSource::Automatic
            && let Some(offer) = self.notice.as_ref().and_then(Notice::offer)
        {
            self.prompted_version = Some(offer.version.to_string());
        }
        if source != PromptSource::Recovered {
            self.pending = None;
        }
        self.prompt_claimed = true;
        Some(prompt)
    }

    pub fn explicit_window(&self) -> Option<u64> {
        self.explicit_window
    }

    pub fn user_actions_busy(&self) -> bool {
        self.worker_busy() || self.pending.is_some_and(PromptSource::explicit)
    }

    pub fn finish_prompt(
        &mut self,
        prompt: Prompt,
        selection: usize,
        window: u64,
    ) -> Option<String> {
        debug_assert!(self.prompt_claimed);
        self.prompt_claimed = false;
        // Every window needs to refresh the shared offer's hit target after a
        // manual result, even when Later/Release Page leave the notice intact.
        self.revision = self.revision.wrapping_add(1);
        match prompt {
            Prompt::Available(_, None) if selection == 0 => self.restart_from(window),
            Prompt::Available(_, _) if selection == 2 => self.skip(),
            Prompt::Available(offer, blocked) => {
                // A claim has no concurrent check or skip worker. Commit after the
                // alert returns, before a queued Quit can terminate the process.
                if let Err(error) =
                    State::record_prompt(&self.data, &offer.version, SystemTime::now())
                {
                    eprintln!("velocity: could not remember update prompt: {error}");
                }
                return (selection == 0 && blocked.is_some()).then(|| offer.notes());
            }
            Prompt::Current | Prompt::CheckFailed(_) if self.armed.is_some() => {
                self.restore_ready();
            }
            _ => (),
        }
        None
    }

    fn restore_ready(&mut self) {
        self.set(
            self.armed
                .as_ref()
                .map(|(offer, _)| Notice::Ready(offer.clone())),
        );
    }

    fn run(&mut self, operation: impl FnOnce() -> Reply + Send + 'static) -> bool {
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("velocity-update".into())
            .spawn(move || {
                let _ = tx.send(operation());
            })
            .is_err()
        {
            return false;
        }
        self.worker = Some(rx);
        true
    }

    pub fn check_from(&mut self, window: u64, source: UpdateSource) {
        if !self.user_actions_busy() {
            self.explicit_window = Some(window);
            self.check(true, source);
        }
    }

    fn check(&mut self, manual: bool, source: UpdateSource) {
        if self.user_actions_busy() || !manual && self.armed.is_some() {
            return;
        }
        let data = self.data.clone();
        let force = !manual && self.first_check;
        if manual {
            self.set(Some(Notice::Checking));
        }
        if !self.run(move || {
            let now = SystemTime::now();
            let mut state = State::load(&data);
            let result = Client::new(VERSION, Platform::current())
                .map(|client| client.with_source(source))
                .and_then(|client| {
                    if force {
                        client.check_forced(&data, &mut state, now, manual)
                    } else {
                        client.check(&data, &mut state, now, manual)
                    }
                })
                .map(|outcome| match outcome {
                    Outcome::NotDue => Checked::NotDue,
                    Outcome::Current => Checked::Current,
                    Outcome::Skipped(_) => Checked::Skipped,
                    Outcome::Available(offer) => {
                        let install = std::env::current_exe()
                            .map_err(|_| Reason::ManualInstall)
                            .and_then(|exe| {
                                Install::detect(&exe, Platform::current(), VERSION)
                                    .and_then(|install| install.accepts(&offer).map(|()| install))
                                    .map_err(|error| error.reason)
                            });
                        let source = if manual {
                            PromptSource::Manual
                        } else {
                            PromptSource::Automatic
                        };
                        Checked::Available(Box::new(Notice::Available(offer, install)), source)
                    }
                })
                .map_err(|error| error.reason);
            let due = state.due_in(SystemTime::now());
            Reply::Checked(
                if due.is_zero() { CHECK_INTERVAL } else { due },
                result,
                manual,
            )
        }) {
            self.next = Instant::now() + CHECK_INTERVAL;
            if manual {
                self.show_result(Notice::Error(Reason::State, None), PromptSource::Manual);
            }
        }
        self.first_check = false;
    }

    pub fn restart_from(&mut self, window: u64) {
        self.explicit_window = Some(window);
        self.stage(true);
    }

    pub fn stage(&mut self, restart: bool) {
        if self.worker_busy() {
            return;
        }
        let offer = match &self.notice {
            Some(Notice::Available(offer, Ok(_)) | Notice::Ready(offer)) => offer,
            _ => return,
        };
        if self
            .armed
            .as_ref()
            .is_some_and(|(armed, _)| armed.version == offer.version)
        {
            self.immediate = restart;
            self.apply_on_quit = true;
            return;
        }
        let Some(Notice::Available(offer, Ok(install))) = self.notice.take() else {
            return;
        };
        let data = self.data.clone();
        #[cfg(test)]
        let stage_fixture = self.stage_fixture;
        self.stage_restart = restart;
        self.set(Some(Notice::Downloading(offer.clone())));
        if !self.run(move || {
            #[cfg(test)]
            if let Some(reason) = stage_fixture {
                return Reply::Staged(offer, Err(reason), restart);
            }
            let result = Client::new(VERSION, Platform::current())
                .and_then(|client| install.stage(&client, &data, offer.clone()))
                .map(Box::new)
                .map_err(|error| error.reason);
            Reply::Staged(offer, result, restart)
        }) {
            self.stage_failed(Reason::State, None, restart);
        }
    }

    fn stage_failed(&mut self, reason: Reason, offer: Option<Offer>, restart: bool) {
        let notice = Notice::Error(reason, offer);
        if restart {
            self.show_result(notice, PromptSource::InstallFailure);
        } else {
            self.set(Some(notice));
        }
    }

    pub fn later(&mut self) {
        if !self.worker_busy() {
            self.armed = None;
            self.immediate = false;
            self.apply_on_quit = false;
            self.set(None);
        }
    }

    pub fn skip(&mut self) {
        if self.worker_busy() {
            return;
        }
        let offer = match &self.notice {
            Some(Notice::Available(offer, _) | Notice::Ready(offer)) => offer.clone(),
            _ => return,
        };
        if self
            .armed
            .as_ref()
            .is_some_and(|(armed, _)| armed.version == offer.version)
        {
            self.armed = None;
            self.immediate = false;
            self.apply_on_quit = false;
        }
        let data = self.data.clone();
        if !self.run(move || Reply::Skipped(State::skip(&data, offer.version))) {
            self.set(Some(Notice::Error(Reason::State, None)));
        } else {
            self.restore_ready();
        }
    }

    pub fn poll(&mut self, automatic: bool, source: UpdateSource, now: Instant) {
        if let Some(worker) = &self.worker {
            let reply = worker.try_recv();
            if matches!(reply, Err(TryRecvError::Empty)) {
                return;
            }
            self.worker = None;
            match reply {
                Ok(Reply::Checked(due, result, manual)) => {
                    self.next = now + due;
                    if manual || automatic {
                        match result {
                            Ok(Checked::Available(notice, source)) => {
                                let notice = match (&self.armed, *notice) {
                                    (Some((armed, _)), Notice::Available(offer, _))
                                        if armed.version == offer.version =>
                                    {
                                        Notice::Ready(offer)
                                    }
                                    (_, notice) => notice,
                                };
                                self.show_result(notice, source);
                            }
                            Ok(Checked::Current) if manual => {
                                self.show_result(Notice::Current, PromptSource::Manual);
                            }
                            Err(reason) if manual => {
                                self.show_result(Notice::Error(reason, None), PromptSource::Manual);
                            }
                            Ok(Checked::Current | Checked::Skipped)
                                if matches!(self.notice, Some(Notice::Available(..))) =>
                            {
                                self.set(None)
                            }
                            _ => (),
                        }
                    }
                }
                Ok(Reply::Staged(offer, Ok(stage), restart)) => {
                    self.armed = Some((offer.clone(), stage));
                    self.immediate = restart;
                    self.apply_on_quit = true;
                    self.set(Some(Notice::Ready(offer)));
                }
                Ok(Reply::Staged(offer, Err(reason), restart)) => {
                    self.stage_failed(reason, Some(offer), restart);
                }
                Ok(Reply::Skipped(Ok(()))) => {
                    self.revision = self.revision.wrapping_add(1);
                }
                Ok(Reply::Skipped(Err(error))) => self.set(Some(Notice::Error(error.reason, None))),
                _ => {
                    self.next = now + CHECK_INTERVAL;
                    match &self.notice {
                        Some(Notice::Checking) => self
                            .show_result(Notice::Error(Reason::State, None), PromptSource::Manual),
                        Some(Notice::Downloading(offer)) => {
                            self.stage_failed(
                                Reason::State,
                                Some(offer.clone()),
                                self.stage_restart,
                            );
                        }
                        _ => (),
                    }
                }
            }
        }
        if automatic && now >= self.next {
            self.check(false, source);
        }
    }

    pub fn take_immediate(&mut self) -> bool {
        std::mem::take(&mut self.immediate)
    }

    pub fn preparing_quit(&self) -> bool {
        self.apply_on_quit && self.armed.is_some() && !self.system_ending
    }

    pub fn cancel_restart(&mut self) {
        self.apply_on_quit = false;
    }

    pub fn worker_busy(&self) -> bool {
        self.worker.is_some() || self.prompt_claimed
    }

    pub fn awaiting_startup(&self) -> bool {
        self.startup_ticket.is_some()
    }

    pub fn fail_startup(&mut self) {
        self.startup_failed = true;
    }

    pub fn ending_session(&mut self) {
        self.system_ending = true;
    }

    pub fn quit_approved(&mut self) -> bool {
        if !self.preparing_quit() {
            return true;
        }
        if let Some((_, stage)) = self.armed.take()
            && let Err(error) = stage.launch()
        {
            eprintln!("velocity: could not start update helper: {error}");
            self.apply_on_quit = false;
            self.set(Some(Notice::Error(error.reason, None)));
            return false;
        }
        true
    }

    pub fn confirm_startup(&mut self) {
        if self.startup_failed {
            return;
        }
        if let Some(ticket) = self.startup_ticket.take()
            && let Err(error) = std::fs::File::create_new(ticket).and_then(|mut f| {
                use std::io::Write;
                write!(f, "{}", std::process::id())
            })
        {
            eprintln!("velocity: could not confirm update startup: {error}");
        }
    }

    #[cfg(test)]
    pub fn fixture_checked(&mut self, manual: bool, result: Result<Option<Notice>, Reason>) {
        if manual {
            self.set(Some(Notice::Checking));
        }
        let (tx, rx) = mpsc::channel();
        tx.send(Reply::Checked(
            CHECK_INTERVAL,
            result.map(|notice| {
                notice.map_or(Checked::Current, |notice| {
                    Checked::Available(
                        Box::new(notice),
                        if manual {
                            PromptSource::Manual
                        } else {
                            PromptSource::Automatic
                        },
                    )
                })
            }),
            manual,
        ))
        .unwrap();
        self.worker = Some(rx);
    }

    #[cfg(test)]
    pub fn fixture_stage_failure(&mut self, reason: Reason) {
        self.stage_fixture = Some(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> PromptContext {
        PromptContext {
            automatic_enabled: true,
            active: true,
            key: true,
            visible: true,
            explicit_target: true,
            quiet_for: PROMPT_IDLE,
            since_input: Some(INPUT_IDLE),
            ..PromptContext::default()
        }
    }

    #[test]
    fn automatic_update_prompt_gates_and_manual_exceptions() {
        let auto = PromptSource::Automatic;
        let idle = ready();
        assert!(prompt_allowed(auto, idle));
        assert!(prompt_allowed(PromptSource::Recovered, idle));
        for blocked in [
            PromptContext {
                active: false,
                ..idle
            },
            PromptContext { key: false, ..idle },
            PromptContext {
                visible: false,
                ..idle
            },
            PromptContext {
                settings: true,
                ..idle
            },
            PromptContext {
                modal: true,
                ..idle
            },
            PromptContext { ime: true, ..idle },
            PromptContext {
                mouse: true,
                ..idle
            },
            PromptContext {
                dragging_tab: true,
                ..idle
            },
            PromptContext {
                overlay: true,
                ..idle
            },
            PromptContext {
                automatic_enabled: false,
                ..idle
            },
            PromptContext {
                quiet_for: Duration::from_millis(1499),
                ..idle
            },
            PromptContext {
                since_input: Some(Duration::from_millis(2999)),
                ..idle
            },
        ] {
            assert!(!prompt_allowed(auto, blocked), "{blocked:?}");
            assert!(
                !prompt_allowed(PromptSource::Recovered, blocked),
                "{blocked:?}"
            );
        }
        let busy = PromptContext {
            automatic_enabled: false,
            active: false,
            key: false,
            visible: false,
            dragging_tab: true,
            overlay: true,
            quiet_for: Duration::ZERO,
            since_input: Some(Duration::ZERO),
            ..idle
        };
        assert!(prompt_allowed(PromptSource::Manual, busy));
        assert!(!prompt_allowed(
            PromptSource::Manual,
            PromptContext { ime: true, ..busy }
        ));
        assert!(!prompt_allowed(
            PromptSource::Manual,
            PromptContext {
                mouse: true,
                ..busy
            }
        ));
    }

    #[test]
    fn a_launch_prompts_per_session_and_one_version_prompts_once() {
        let data = tempfile::tempdir().unwrap();
        let mut updates = Updates::new(data.path().into(), Instant::now(), None, false);
        let offer = Offer::test_offer("9.0.0", "notes");
        updates.fixture_checked(
            false,
            Ok(Some(Notice::Available(
                offer.clone(),
                Err(Reason::ManualInstall),
            ))),
        );
        updates.poll(true, UpdateSource::default(), Instant::now());
        let prompt = updates.claim_prompt(ready()).expect("launch prompt");
        updates.finish_prompt(prompt, 1, 1);

        // The two-hour check finds the same version: the session stays quiet.
        updates.fixture_checked(
            false,
            Ok(Some(Notice::Available(offer, Err(Reason::ManualInstall)))),
        );
        updates.poll(true, UpdateSource::default(), Instant::now());
        assert!(updates.claim_prompt(ready()).is_none());

        // A newer release prompts again without a restart.
        let newer = Offer::test_offer("9.1.0", "notes");
        updates.fixture_checked(
            false,
            Ok(Some(Notice::Available(newer, Err(Reason::ManualInstall)))),
        );
        updates.poll(true, UpdateSource::default(), Instant::now());
        let prompt = updates.claim_prompt(ready()).expect("newer version prompt");
        updates.finish_prompt(prompt, 1, 1);

        // A new session offers its launch prompt again for an already shown version.
        let mut next_session = Updates::new(data.path().into(), Instant::now(), None, false);
        let offer = Offer::test_offer("9.0.0", "notes");
        next_session.fixture_checked(
            false,
            Ok(Some(Notice::Available(offer, Err(Reason::ManualInstall)))),
        );
        next_session.poll(true, UpdateSource::default(), Instant::now());
        assert!(matches!(
            next_session.claim_prompt(ready()),
            Some(Prompt::Available(..))
        ));
    }

    #[test]
    fn recovered_prompt_is_consumed_once_and_automatic_failures_stay_silent() {
        let data = tempfile::tempdir().unwrap();
        let mut updates = Updates::new(data.path().into(), Instant::now(), None, true);
        updates.fixture_checked(false, Err(Reason::Network));
        updates.poll(true, UpdateSource::default(), Instant::now());
        assert!(matches!(updates.notice, Some(Notice::Recovered)));
        let prompt = updates.claim_prompt(ready()).unwrap();
        assert!(matches!(prompt, Prompt::Recovered));
        assert!(updates.claim_prompt(ready()).is_none());
        updates.finish_prompt(prompt, 0, 1);
        assert!(updates.claim_prompt(ready()).is_none());
    }
}
