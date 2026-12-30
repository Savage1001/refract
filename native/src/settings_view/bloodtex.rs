use super::*;
use refract_native::updates::bloodtex;

#[derive(Clone)]
pub(super) enum BloodTexStatus {
    Unsupported,
    Idle,
    Checking,
    Downloading(u8),
    Ready(String),
    Installing,
    Current,
    Installed,
    Error(String),
}

impl BloodTexStatus {
    fn busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading(_) | Self::Installing
        )
    }

    fn message(&self) -> String {
        match self {
            Self::Unsupported => "BloodTex is available on Windows x64.".into(),
            Self::Idle => "Check GitHub for new BloodTex releases.".into(),
            Self::Checking => "Checking GitHub releases…".into(),
            Self::Downloading(_) => "Downloading the BloodTex update…".into(),
            Self::Ready(version) => format!("{version} is ready to install."),
            Self::Installing => "Installing BloodTex…".into(),
            Self::Current => "BloodTex is up to date.".into(),
            Self::Installed => "Updated for your next compile.".into(),
            Self::Error(_) => "Check for updates to retry.".into(),
        }
    }
}

#[derive(Clone)]
pub(super) struct BloodTexPanel {
    pub(super) status: BloodTexStatus,
    pub(super) version: String,
    check_focus: FocusHandle,
    install_focus: FocusHandle,
}

impl BloodTexPanel {
    pub(super) fn new(profile: &Path, cx: &mut Context<Library>) -> Self {
        Self {
            status: if bloodtex::SUPPORTED {
                BloodTexStatus::Idle
            } else {
                BloodTexStatus::Unsupported
            },
            version: if bloodtex::SUPPORTED {
                bloodtex::current_version(profile).to_string()
            } else {
                String::new()
            },
            check_focus: cx.focus_handle().tab_stop(true),
            install_focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn is_focused(&self, window: &Window) -> bool {
        self.check_focus.is_focused(window) || self.install_focus.is_focused(window)
    }

    #[cfg(all(feature = "ui-tests", not(test), any(windows, target_os = "macos")))]
    pub(super) fn focus(&self, window: &mut Window, cx: &mut Context<Library>) {
        window.focus(&self.check_focus, cx);
    }

    pub(super) fn render(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> Div {
        let ready = matches!(self.status, BloodTexStatus::Ready(_));
        let disabled = self.status.busy() || matches!(self.status, BloodTexStatus::Unsupported);
        let version = if self.version.is_empty() {
            "Unavailable".into()
        } else {
            format!("Version {}", self.version)
        };
        let details = settings_details(version, self.status.message(), None, None, palette)
            .debug_selector(|| "settings-bloodtex-status".into());
        let check_library = library.clone();
        let check = settings_button("check-bloodtex-updates", palette)
            .label("Check for updates")
            .track_focus(&self.check_focus)
            .disabled(disabled)
            .when(disabled, |button| button.opacity(0.55).cursor_default())
            .on_click(move |_, window, app| {
                let _ = check_library.update(app, |library, cx| library.check_bloodtex(window, cx));
            });
        let row = settings_row().debug_selector(|| "settings-bloodtex".into());
        let row = if ready {
            let install = accent_button("install-bloodtex-update", "Install update", palette, app)
                .track_focus(&self.install_focus)
                .on_click(move |_, window, app| {
                    let _ = library.update(app, |library, cx| library.install_bloodtex(window, cx));
                });
            row.child(details).child(
                settings_controls()
                    .w_full()
                    .mt(px(10.))
                    .child(check)
                    .child(install),
            )
        } else {
            row.child(settings_line().child(details).child(check.ml_auto()))
        };
        let row = match &self.status {
            BloodTexStatus::Downloading(percent) => row.child(
                settings_feedback(palette).child(
                    settings_progress(*percent, palette)
                        .debug_selector(|| "settings-bloodtex-progress".into()),
                ),
            ),
            BloodTexStatus::Error(error) => row.child(
                settings_feedback(palette).child(
                    div()
                        .text_color(rgb(palette.warning))
                        .child(error.clone())
                        .debug_selector(|| "settings-bloodtex-error".into()),
                ),
            ),
            _ => row,
        };
        reveal_control(row, scroll)
    }
}

impl Library {
    fn check_bloodtex(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !bloodtex::SUPPORTED || self.preparing_exit() || self.settings.bloodtex_work.is_some() {
            return;
        }
        self.settings.prepared_bloodtex = None;
        self.settings.bloodtex.status = BloodTexStatus::Checking;
        let profile = self.profile.dir().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (progress, updates) = async_channel::bounded(101);
        let operation = cx.background_executor().spawn(async move {
            let version = bloodtex::current_version(&profile);
            let result = bloodtex::check(&profile, &worker_cancel, |percent| {
                let _ = progress.try_send(percent);
            });
            (version, result)
        });
        self.settings.bloodtex_work = Some(UpdateWork {
            cancel,
            _task: cx.spawn_in(window, async move |library, cx| {
                while let Ok(percent) = updates.recv().await {
                    let _ = library.update_in(cx, |library, _, cx| {
                        library.settings.bloodtex.status = BloodTexStatus::Downloading(percent);
                        cx.notify();
                    });
                }
                let (version, result) = operation.await;
                let _ = library.update_in(cx, |library, _, cx| {
                    let settings = &mut library.settings;
                    settings.bloodtex_work = None;
                    settings.bloodtex.version = version.to_string();
                    settings.bloodtex.status = match result {
                        Ok(Some(prepared)) => {
                            let version = prepared.version().to_string();
                            settings.prepared_bloodtex = Some(prepared);
                            BloodTexStatus::Ready(version)
                        }
                        Ok(None) => BloodTexStatus::Current,
                        Err(error) => BloodTexStatus::Error(format!(
                            "Couldn’t check for a BloodTex update. {error}"
                        )),
                    };
                    cx.notify();
                });
            }),
        });
        cx.notify();
    }

    fn install_bloodtex(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.settings.bloodtex_work.is_some() {
            return;
        }
        let Some(prepared) = self.settings.prepared_bloodtex.take() else {
            return;
        };
        window.focus(&self.settings.bloodtex.check_focus, cx);
        self.settings.bloodtex.status = BloodTexStatus::Installing;
        let operation = cx
            .background_executor()
            .spawn(async move { prepared.install() });
        self.settings.bloodtex_work = Some(UpdateWork {
            cancel: Arc::new(AtomicBool::new(false)),
            _task: cx.spawn_in(window, async move |library, cx| {
                let result = operation.await;
                let _ = library.update_in(cx, |library, _, cx| {
                    let settings = &mut library.settings;
                    settings.bloodtex_work = None;
                    settings.bloodtex.status = match result {
                        Ok(version) => {
                            settings.bloodtex.version = version.to_string();
                            BloodTexStatus::Installed
                        }
                        Err(error) => BloodTexStatus::Error(format!(
                            "Couldn’t install the BloodTex update. {error}"
                        )),
                    };
                    cx.notify();
                });
            }),
        });
        cx.notify();
    }
}
