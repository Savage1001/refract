use super::{Library, Palette};
use crate::settings_view::{
    reveal_control, settings_button, settings_connection_pill, settings_controls, settings_details,
    settings_feedback, settings_line, settings_progress, settings_row, settings_select,
};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, ScrollHandle, SharedString, Subscription, Task,
    WeakEntity, Window, div, prelude::*, px,
};
use gpui_component::{
    button::Button,
    select::{SelectEvent, SelectItem, SelectState},
};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use refract_native::codex_account::CodexAccount;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use refract_native::managed_codex::UNSUPPORTED_PLATFORM;
use refract_native::{
    codex_connection::CodexMode, conversation::Provider, managed_codex::RuntimeProgress,
};
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use std::path::PathBuf;
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone)]
struct ModeChoice(CodexMode);

impl SelectItem for ModeChoice {
    type Value = CodexMode;

    fn title(&self) -> SharedString {
        match self.0 {
            CodexMode::Account => "ChatGPT account",
            CodexMode::Cli => "Codex CLI",
        }
        .into()
    }

    fn value(&self) -> &CodexMode {
        &self.0
    }
}

#[derive(Clone)]
struct AccountDisplay {
    mode: CodexMode,
    installed: bool,
    signed_in: bool,
    email: Option<String>,
    has_registration: bool,
    remembered: Option<String>,
}

impl AccountDisplay {
    fn empty(mode: CodexMode) -> Self {
        Self {
            mode,
            installed: false,
            signed_in: false,
            email: None,
            has_registration: false,
            remembered: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum AccountAction {
    Select(CodexMode),
    SignIn { new_registration: bool },
    SignOut,
}

enum AccountEvent {
    Status(&'static str, Option<u8>),
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    OpenBrowser(String),
}

struct AccountWork {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for AccountWork {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
pub(super) struct AccountProfile {
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    path: PathBuf,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    service: Arc<CodexAccount>,
}

impl AccountProfile {
    fn new(profile: &Path) -> Self {
        Self {
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            path: profile.to_path_buf(),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            service: Arc::new(CodexAccount::new(profile.to_path_buf())),
        }
    }

    fn status(&self) -> io::Result<AccountDisplay> {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            let status = self.service.status()?;
            Ok(AccountDisplay {
                mode: status.mode,
                installed: status.installed,
                signed_in: status.signed_in,
                email: status.email,
                has_registration: status.has_registration,
                remembered: status.remembered,
            })
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        Ok(AccountDisplay::empty(CodexMode::load(&self.path)))
    }

    fn run(
        &self,
        action: AccountAction,
        cancelled: &AtomicBool,
        updates: &async_channel::Sender<AccountEvent>,
    ) -> io::Result<Option<&'static str>> {
        let progress = |progress| {
            let event = match progress {
                RuntimeProgress::Downloading(percent) => {
                    AccountEvent::Status("Downloading the Codex runtime…", Some(percent))
                }
                RuntimeProgress::Installing => {
                    AccountEvent::Status("Installing the Codex runtime…", None)
                }
            };
            let _ = updates.try_send(event);
        };
        match action {
            AccountAction::Select(mode) => {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                self.service.select(mode)?;
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                {
                    mode.save(&self.path)?;
                    if mode == CodexMode::Account {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            UNSUPPORTED_PLATFORM,
                        ));
                    }
                }
            }
            AccountAction::SignIn { new_registration } => {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                self.service.sign_in(
                    new_registration,
                    |url| {
                        let _ = updates.try_send(AccountEvent::Status(
                            "Finish signing in in your browser.",
                            None,
                        ));
                        updates
                            .try_send(AccountEvent::OpenBrowser(url.to_owned()))
                            .map_err(|_| io::Error::other("Could not open ChatGPT sign-in."))
                    },
                    cancelled,
                    progress,
                )?;
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                {
                    let _ = (new_registration, progress);
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        UNSUPPORTED_PLATFORM,
                    ));
                }
            }
            AccountAction::SignOut =>
            {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                if !self.service.sign_out(cancelled)? {
                    return Ok(Some(
                        "Signed out on this device. You can also disconnect Refract in ChatGPT Settings.",
                    ));
                }
            }
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let _ = (cancelled, progress);
        Ok(None)
    }
}

pub(super) struct AccountControls {
    profile: AccountProfile,
    selector: Entity<SelectState<Vec<ModeChoice>>>,
    _select: Subscription,
    action_focus: [FocusHandle; 4],
    display: AccountDisplay,
    refresh: Option<Task<()>>,
    work: Option<AccountWork>,
    message: Option<String>,
    percent: Option<u8>,
    can_cancel: bool,
}

pub(super) struct AccountSection {
    selector: Entity<SelectState<Vec<ModeChoice>>>,
    action_focus: [FocusHandle; 4],
    display: AccountDisplay,
    message: Option<String>,
    percent: Option<u8>,
    busy: bool,
    can_cancel: bool,
}

impl AccountControls {
    pub(super) fn new(
        profile: &Path,
        shared_profile: Option<AccountProfile>,
        window: &mut Window,
        cx: &mut Context<Library>,
    ) -> Self {
        let mode = CodexMode::load(profile);
        let selector = cx.new(|cx| {
            let options = vec![ModeChoice(CodexMode::Account), ModeChoice(CodexMode::Cli)];
            let mut state = SelectState::new(options, None, window, cx);
            state.set_selected_value(&mode, window, cx);
            state
        });
        let select = cx.subscribe_in(&selector, window, |library, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(mode)) = event
                && library.settings.account.display.mode != *mode
            {
                library.account_action(AccountAction::Select(*mode), window, cx);
            }
        });
        Self {
            profile: shared_profile.unwrap_or_else(|| AccountProfile::new(profile)),
            selector,
            _select: select,
            action_focus: std::array::from_fn(|_| cx.focus_handle()),
            display: AccountDisplay::empty(mode),
            refresh: None,
            work: None,
            message: None,
            percent: None,
            can_cancel: false,
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub(super) fn service(&self) -> Arc<CodexAccount> {
        self.profile.service.clone()
    }

    pub(super) fn profile(&self) -> AccountProfile {
        self.profile.clone()
    }

    pub(super) fn focus_handle(&self, app: &App) -> FocusHandle {
        self.selector.read(app).focus_handle(app)
    }

    pub(super) fn busy(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn cancel_setup(&self) {
        if self.can_cancel
            && let Some(work) = &self.work
        {
            work.cancel.store(true, Ordering::Release);
        }
    }

    pub(super) fn section(&self) -> AccountSection {
        AccountSection {
            selector: self.selector.clone(),
            action_focus: self.action_focus.clone(),
            display: self.display.clone(),
            message: self.message.clone(),
            percent: self.percent,
            busy: self.work.is_some(),
            can_cancel: self.can_cancel,
        }
    }

    fn apply_status(
        &mut self,
        status: io::Result<AccountDisplay>,
        window: &mut Window,
        cx: &mut App,
    ) {
        match status {
            Ok(status) => {
                self.display = status;
                let mode = self.display.mode;
                self.selector.update(cx, |selector, cx| {
                    selector.set_selected_value(&mode, window, cx)
                });
            }
            Err(_) if self.message.is_none() => {
                self.message = Some("Could not read Codex settings.".into());
            }
            Err(_) => {}
        }
    }
}

impl AccountSection {
    #[cfg(all(feature = "ui-tests", any(test, target_os = "macos")))]
    pub(super) fn set_fixture_runtime(&mut self, installed: bool, signed_in: bool) {
        self.display = AccountDisplay {
            installed,
            signed_in,
            ..AccountDisplay::empty(CodexMode::Account)
        };
    }

    pub(super) fn focused_action(&self, window: &Window) -> Option<&FocusHandle> {
        self.action_focus
            .iter()
            .find(|focus| focus.is_focused(window))
    }

    pub(super) fn connection_status(&self) -> (&'static str, String, bool) {
        let display = &self.display;
        match (display.mode, display.installed, display.signed_in) {
            (CodexMode::Cli, _, _) => ("CLI", "Using local Codex CLI".into(), true),
            (_, false, _) => (
                "Setup needed",
                "Download the Codex runtime to continue.".into(),
                false,
            ),
            (_, true, true) => (
                "Connected",
                display.email.as_ref().map_or_else(
                    || "Signed in to ChatGPT.".into(),
                    |email| format!("Signed in as {email}"),
                ),
                true,
            ),
            (_, true, false) => (
                "Not signed in",
                "Connect your ChatGPT account to use Codex.".into(),
                false,
            ),
        }
    }

    pub(super) fn contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        reveal: Option<(&FocusHandle, &ScrollHandle)>,
    ) -> impl IntoElement {
        let display = &self.display;
        let (status, subtitle, connected) = self.connection_status();
        let account_button = |id, label: String, action| {
            let owner = library.clone();
            settings_button(id, palette)
                .label(label)
                .max_w_full()
                .on_click(move |_, window, cx| {
                    let _ =
                        owner.update(cx, |library, cx| library.account_action(action, window, cx));
                })
        };
        let [connect_focus, another_focus, sign_out_focus, cancel_focus] = &self.action_focus;
        let reveal_action = |button: Button, focus: &FocusHandle| {
            let scroll = reveal
                .filter(|(focused, _)| *focused == focus)
                .map(|(_, scroll)| scroll.clone());
            reveal_control(button.track_focus(focus), scroll)
        };
        let cancel = library.clone();
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "Codex",
                        subtitle,
                        Some(Provider::Codex),
                        Some(settings_connection_pill(status, connected, palette)),
                        palette,
                    ))
                    .child(settings_select(
                        "settings-codex-connection",
                        "Codex connection",
                        &self.selector,
                        palette,
                        px(172.),
                        self.busy,
                    )),
            )
            .when(display.mode == CodexMode::Account, |row| {
                row.child(
                    settings_feedback(palette)
                        .when_some(self.percent, |feedback, percent| {
                            feedback.child(settings_progress(percent, palette))
                        })
                        .when_some(self.message.clone(), |feedback, message| {
                            feedback.child(div().child(message))
                        })
                        .when(!self.busy || self.can_cancel, |feedback| {
                            feedback.child(
                                settings_controls()
                                    .w_full()
                                    .when(self.busy, |actions| {
                                        actions.child(reveal_action(
                                            settings_button("cancel-codex", palette)
                                                .label("Cancel")
                                                .on_click(move |_, _, app| {
                                                    let _ = cancel.update(app, |library, cx| {
                                                        library.settings.account.cancel_setup();
                                                        library.settings.account.can_cancel = false;
                                                        cx.notify();
                                                    });
                                                }),
                                            cancel_focus,
                                        ))
                                    })
                                    .when(
                                        !self.busy && (!display.installed || !display.signed_in),
                                        |actions| {
                                            let label = if !display.installed {
                                                "Download Codex".into()
                                            } else {
                                                display.remembered.as_ref().map_or_else(
                                                    || "Continue with ChatGPT".into(),
                                                    |email| format!("Reconnect {email}"),
                                                )
                                            };
                                            actions.child(reveal_action(
                                                account_button(
                                                    "continue-with-chatgpt",
                                                    label,
                                                    AccountAction::SignIn {
                                                        new_registration: false,
                                                    },
                                                )
                                                .when(!display.installed && !display.signed_in, |button| {
                                                    button.tooltip("Download Codex and continue to ChatGPT sign-in")
                                                }),
                                                connect_focus,
                                            ))
                                            .when(display.has_registration && !display.signed_in, |actions| {
                                                actions.child(reveal_action(account_button(
                                                    "another-chatgpt-account",
                                                    "Use another account".into(),
                                                    AccountAction::SignIn {
                                                        new_registration: true,
                                                    },
                                                ), another_focus))
                                            })
                                        },
                                    )
                                    .when(!self.busy && display.signed_in, |actions| {
                                        actions.child(reveal_action(account_button(
                                            "sign-out-chatgpt",
                                            "Sign out".into(),
                                            AccountAction::SignOut,
                                        ), sign_out_focus))
                                    }),
                            )
                        }),
                )
            })
    }
}

impl Library {
    pub(super) fn refresh_account_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        let account = &mut self.settings.account;
        if account.refresh.is_some() || account.work.is_some() {
            return;
        }
        let profile = account.profile.clone();
        let status = cx
            .background_executor()
            .spawn(async move { profile.status() });
        account.refresh = Some(cx.spawn_in(window, async move |library, cx| {
            let status = status.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.account.refresh = None;
                library.settings.account.apply_status(status, window, cx);
                cx.notify();
            });
        }));
    }

    pub(super) fn account_action(
        &mut self,
        action: AccountAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() || self.settings.account.work.is_some() {
            return;
        }
        // Warm Codex sessions retain the connection that started them.
        self.invalidate_warm_process();
        self.invalidate_open_tabs_warm_processes(window, cx);
        let account = &mut self.settings.account;
        account.refresh = None;
        if let AccountAction::Select(mode) = action {
            account.display.mode = mode;
        }
        account.can_cancel = !matches!(action, AccountAction::SignOut | AccountAction::Select(_));
        account.message = Some(
            match action {
                AccountAction::SignOut => "Signing out of ChatGPT…",
                AccountAction::SignIn { .. } => "Preparing ChatGPT sign-in…",
                _ => "Updating Codex settings…",
            }
            .into(),
        );
        account.percent = None;
        let profile = account.profile.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        let (updates, events) = async_channel::bounded(104);
        let work = cx.background_executor().spawn(async move {
            let result = profile.run(action, &cancelled, &updates);
            let status = profile.status();
            (result, status)
        });
        account.work =
            Some(AccountWork {
                cancel,
                _task: cx.spawn_in(window, async move |library, cx| {
                    while let Ok(event) = events.recv().await {
                        let _ =
                            library.update_in(cx, |library, _, cx| {
                                match event {
                                    AccountEvent::Status(message, percent) => {
                                        library.settings.account.message = Some(message.into());
                                        library.settings.account.percent = percent;
                                    }
                                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                                    AccountEvent::OpenBrowser(url) => {
                                        if library.settings.account.work.as_ref().is_some_and(
                                            |work| !work.cancel.load(Ordering::Acquire),
                                        ) {
                                            cx.open_url(&url);
                                        }
                                    }
                                }
                                cx.notify();
                            });
                    }
                    let (result, status) = work.await;
                    let _ = library.update_in(cx, |library, window, cx| {
                        let account = &mut library.settings.account;
                        account.work = None;
                        account.can_cancel = false;
                        account.percent = None;
                        account.message = match result {
                            Ok(notice) => notice.map(str::to_owned),
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => None,
                            Err(error) => Some(error.to_string()),
                        };
                        account.apply_status(status, window, cx);
                        if !library.preparing_exit() {
                            library.refresh_provider_models(Provider::Codex, window, cx);
                            library.refresh_open_tabs_provider_models(Provider::Codex, window, cx);
                        }
                        library.resume_navigation(window, cx);
                        cx.notify();
                    });
                }),
            });
        cx.notify();
    }
}
