use super::{
    Library, Palette, settings_button, settings_controls, settings_details, settings_feedback,
    settings_line, settings_row,
};
use crate::conversation_view::{
    models::{ModelMenu, ModelPicker, provider_logo, title_case},
    titles::{self, TitleSettings},
};
use gpui::{
    Bounds, Context, Entity, FocusHandle, Pixels, Task, WeakEntity, Window, canvas, div,
    prelude::*, px, rgb,
};
use refract_native::conversation::Provider;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone)]
pub(super) struct Fields {
    anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    focus: FocusHandle,
    reset_focus: FocusHandle,
    label: String,
    provider: Option<Provider>,
    effort: Option<String>,
    message: Option<String>,
    configured: bool,
}

pub(crate) struct Controls {
    pub(super) fields: Fields,
    pub(crate) menu: Option<Entity<ModelMenu>>,
    pub(crate) sources: Vec<(Provider, Entity<ModelPicker>)>,
    pub(crate) selected: Option<TitleSettings>,
    _load: Task<()>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Controls {
    pub(super) fn open(
        profile: std::path::PathBuf,
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))] account: Arc<
            refract_native::codex_account::CodexAccount,
        >,
        window: &mut Window,
        cx: &mut Context<Library>,
    ) -> Self {
        let selected = TitleSettings::load(&profile);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker = cx.background_executor().spawn(async move {
            let workspace = tempfile::tempdir()?;
            Ok::<_, std::io::Error>(titles::discover(
                workspace.path(),
                &profile,
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                account,
                &worker_cancel,
            ))
        });
        let load = cx.spawn_in(window, async move |library, cx| {
            let (result, load_error) = match worker.await {
                Ok(models) => (models, None),
                Err(error) => (
                    Vec::new(),
                    Some(format!(
                        "Couldn’t check model availability ({:?}).",
                        error.kind()
                    )),
                ),
            };
            let _ = library.update_in(cx, |library, _, cx| {
                let Some(controls) = &mut library.settings.title_controls else {
                    return;
                };
                let profile = library.settings.profile.dir();
                controls.sources = result
                    .into_iter()
                    .map(|(provider, mode, models)| {
                        let picker = ModelPicker::title_catalog(
                            provider,
                            mode,
                            models,
                            profile,
                            controls.selected.as_ref(),
                            cx,
                        );
                        (provider, picker)
                    })
                    .collect();
                controls.fields.message = load_error.or_else(|| {
                    controls
                        .sources
                        .is_empty()
                        .then(|| "No connected models were found.".into())
                });
                controls.refresh_label(cx);
                if let Some(menu) = &controls.menu {
                    menu.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
            });
        });
        let mut controls = Self {
            fields: Fields {
                anchor: Rc::default(),
                focus: cx.focus_handle(),
                reset_focus: cx.focus_handle(),
                label: String::new(),
                provider: None,
                effort: None,
                message: Some("Checking model availability…".into()),
                configured: false,
            },
            menu: None,
            sources: Vec::new(),
            selected,
            _load: load,
            cancel,
        };
        controls.refresh_label(cx);
        controls
    }

    pub(crate) fn anchor(&self) -> Option<Bounds<Pixels>> {
        self.fields.anchor.get()
    }

    pub(crate) fn focus(&self) -> &FocusHandle {
        &self.fields.focus
    }

    fn refresh_label(&mut self, cx: &gpui::App) {
        self.fields.configured = self.selected.is_some();
        self.fields.provider = self
            .selected
            .as_ref()
            .and_then(|selected| Provider::parse(&selected.provider).ok());
        self.fields.effort = self.selected.as_ref().map(|selected| {
            selected
                .effort
                .as_deref()
                .map_or_else(|| "Default".into(), title_case)
        });
        self.fields.label = self.selected.as_ref().map_or_else(
            || "Use chat model".into(),
            |selected| {
                self.sources
                    .iter()
                    .find(|(provider, _)| provider.as_str() == selected.provider)
                    .and_then(|(_, picker)| picker.read(cx).title_label())
                    .unwrap_or_else(|| pending_model_label(&selected.model))
            },
        );
    }
}

fn pending_model_label(id: &str) -> String {
    id.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(title_case)
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn pending_title_model_matches_gemini_catalog_label() {
    assert_eq!(
        pending_model_label("gemini-4-hydrogen"),
        "Gemini 4 Hydrogen"
    );
}

impl Fields {
    #[cfg(all(
        feature = "ui-tests",
        any(test, target_os = "macos", target_os = "windows")
    ))]
    pub(super) fn fixture(configured: bool, cx: &Context<Library>) -> Self {
        Self {
            anchor: Rc::default(),
            focus: cx.focus_handle(),
            reset_focus: cx.focus_handle(),
            label: if configured {
                "Gemini 3 Flash"
            } else {
                "Use chat model"
            }
            .into(),
            provider: configured.then_some(Provider::Antigravity),
            effort: configured.then(|| "High".into()),
            message: None,
            configured,
        }
    }

    pub(super) fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window) || self.reset_focus.is_focused(window)
    }

    pub(super) fn contents(
        self,
        owner: WeakEntity<Library>,
        palette: Palette,
        width: Pixels,
    ) -> impl IntoElement {
        let anchor = self.anchor;
        let position_owner = owner.clone();
        let reset = owner.clone();
        let picker_focus = self.focus.clone();
        let accessible_label = std::iter::once("Choose chat title model")
            .chain(std::iter::once(self.label.as_str()))
            .chain(self.effort.as_deref())
            .collect::<Vec<_>>()
            .join(", ");
        let max_width = if self.configured { px(230.) } else { px(150.) };
        let picker_width = (width - px(270.)).clamp(px(94.), max_width);
        let picker = div()
            .id("settings-chat-title-model-anchor")
            .flex_none()
            .max_w_full()
            .relative()
            .child(
                canvas(
                    move |bounds, window, app| {
                        if anchor.replace(Some(bounds)) != Some(bounds) {
                            let owner = position_owner.clone();
                            window.defer(app, move |_, app| {
                                if let Ok(Some(menu)) = owner.read_with(app, |library, _| {
                                    library.settings.title_controls.as_ref()?.menu.clone()
                                }) {
                                    app.notify(menu.entity_id());
                                }
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                settings_button("settings-chat-title-model", palette)
                    .track_focus(&self.focus)
                    .w(picker_width)
                    .max_w_full()
                    .dropdown_caret(true)
                    .accessibility_label(accessible_label)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(px(7.))
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .children(
                                self.provider
                                    .map(|provider| provider_logo(provider, 16., palette)),
                            )
                            .child(div().min_w(px(0.)).truncate().child(self.label))
                            .when_some(self.effort, |row, effort| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_color(rgb(palette.muted))
                                        .child(effort),
                                )
                            }),
                    )
                    .on_click(move |_, window, app| {
                        let _ = owner
                            .update(app, |library, cx| library.open_title_model_menu(window, cx));
                    }),
            );
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "Chat title model",
                        "Model used to automatically name new chats",
                        None,
                        None,
                        palette,
                    ))
                    .child(
                        settings_controls()
                            .child(picker)
                            .when(self.configured, |controls| {
                                controls.child(
                                    settings_button("reset-title-model", palette)
                                        .label("Reset")
                                        .accessibility_label("Use chat model")
                                        .tooltip("Use active chat model")
                                        .track_focus(&self.reset_focus)
                                        .on_click(move |_, window, app| {
                                            let _ = reset.update(app, |library, cx| {
                                                library.save_title_settings(None, cx);
                                                window.focus(&picker_focus, cx);
                                            });
                                        }),
                                )
                            }),
                    ),
            )
            .when_some(self.message, |view, message| {
                view.child(settings_feedback(palette).child(div().child(message)))
            })
    }
}

impl Library {
    pub(crate) fn save_title_settings(
        &mut self,
        selected: Option<TitleSettings>,
        cx: &mut Context<Self>,
    ) {
        let Some(controls) = &mut self.settings.title_controls else {
            return;
        };
        let profile = self.settings.profile.dir();
        let result = match &selected {
            Some(settings) => settings.save(profile),
            None => TitleSettings::reset(profile),
        };
        match result {
            Ok(()) => {
                controls.selected = selected;
                controls.fields.message = None;
                for (_, picker) in &controls.sources {
                    picker.update(cx, |picker, _| {
                        picker.set_title_selection(controls.selected.as_ref())
                    });
                }
                controls.refresh_label(cx);
            }
            Err(error) => {
                controls.fields.message = Some(format!("Couldn’t save the title model. {error}"))
            }
        }
        cx.notify();
    }
}
