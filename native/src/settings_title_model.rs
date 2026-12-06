use super::{Library, Palette, settings_action};
use crate::conversation_view::{
    models::{ModelMenu, ModelPicker, provider_logo, title_case},
    titles::{self, TitleSettings},
};
use gpui::{
    Bounds, Context, Entity, FocusHandle, FontWeight, Pixels, Task, WeakEntity, Window, canvas,
    div, prelude::*, px, rgb,
};
use gpui_component::button::Button;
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
                let profile = &library.settings.profile;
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
                library.settings.refresh_dialog();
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
                    .unwrap_or_else(|| selected.model.clone())
            },
        );
    }
}

impl Fields {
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
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("Chat title model"),
            )
            .child(
                div()
                    .id("settings-chat-title-model-anchor")
                    .debug_selector(|| "settings-chat-title-model".into())
                    .relative()
                    .child(
                        canvas(
                            move |bounds, window, app| {
                                if anchor.replace(Some(bounds)) != Some(bounds) {
                                    let owner = position_owner.clone();
                                    window.defer(app, move |_, app| {
                                        if let Ok(Some(menu)) =
                                            owner.read_with(app, |library, _| {
                                                library
                                                    .settings
                                                    .title_controls
                                                    .as_ref()?
                                                    .menu
                                                    .clone()
                                            })
                                        {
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
                        Button::new("settings-chat-title-model")
                            .cursor_pointer()
                            .track_focus(&self.focus)
                            .outline()
                            .w(width)
                            .accessibility_label(accessible_label)
                            .child(
                                div()
                                    .flex()
                                    .w_full()
                                    .items_center()
                                    .gap(px(7.))
                                    .min_w(px(0.))
                                    .text_size(px(12.))
                                    .children(
                                        self.provider
                                            .map(|provider| provider_logo(provider, 16., palette)),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .when(self.configured, |label| {
                                                label.font_weight(FontWeight::SEMIBOLD)
                                            })
                                            .child(self.label),
                                    )
                                    .when_some(self.effort, |row, effort| {
                                        row.child(
                                            div()
                                                .truncate()
                                                .text_color(rgb(palette.muted))
                                                .child(effort),
                                        )
                                    }),
                            )
                            .on_click(move |_, window, app| {
                                let _ = owner.update(app, |library, cx| {
                                    library.open_title_model_menu(window, cx)
                                });
                            }),
                    ),
            )
            .when(self.configured, |view| {
                view.child(div().flex().child(settings_action(
                    "reset-title-model",
                    "Use chat model",
                    &self.reset_focus,
                    palette,
                    false,
                    true,
                    move |window, app| {
                        let _ = reset.update(app, |library, cx| {
                            library.save_title_settings(None, cx);
                            window.focus(&picker_focus, cx);
                        });
                    },
                )))
            })
            .when_some(self.message, |view, message| {
                view.child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(palette.muted))
                        .child(message),
                )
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
        let profile = &self.settings.profile;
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
        self.settings.refresh_dialog();
        cx.notify();
    }
}
