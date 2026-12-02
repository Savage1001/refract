use super::{Library, Palette};
use crate::conversation_view::titles::{self, TitleModelOption, TitleSettings};
use gpui::{
    Context, Entity, FontWeight, Pixels, SharedString, Subscription, Task, Window, div, prelude::*,
    px, rgb,
};
use gpui_component::select::{SelectEvent, SelectItem, SelectState};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone)]
pub(super) struct Choice<T> {
    label: String,
    value: T,
}

impl<T: Clone + PartialEq + 'static> SelectItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

type ModelKey = Option<(String, String)>;

#[derive(Clone)]
pub(super) struct Fields {
    model: Entity<SelectState<Vec<Choice<ModelKey>>>>,
    effort: Entity<SelectState<Vec<Choice<Option<String>>>>>,
    message: Option<String>,
    effort_available: bool,
}

pub(super) struct Controls {
    pub(super) fields: Fields,
    options: Vec<TitleModelOption>,
    settings: Option<TitleSettings>,
    _subscriptions: [Subscription; 2],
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
        let settings = TitleSettings::load(&profile);
        let model = cx.new(|cx| {
            SelectState::new(Vec::<Choice<ModelKey>>::new(), None, window, cx).searchable(true)
        });
        let effort =
            cx.new(|cx| SelectState::new(Vec::<Choice<Option<String>>>::new(), None, window, cx));
        let model_events = cx.subscribe_in(&model, window, |library, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(key)) = event {
                library.change_title_model(key, window, cx);
            }
        });
        let effort_events = cx.subscribe_in(&effort, window, |library, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(effort)) = event {
                if let Some(mut settings) = library
                    .settings
                    .title_controls
                    .as_ref()
                    .and_then(|controls| controls.settings.clone())
                {
                    settings.effort = effort.clone();
                    library.save_title_settings(Some(settings), window, cx);
                }
            }
        });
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
            let result = worker.await;
            let _ = library.update_in(cx, |library, window, cx| {
                let Some(controls) = &mut library.settings.title_controls else {
                    return;
                };
                controls.options = result.unwrap_or_default();
                controls.fields.message = controls
                    .options
                    .is_empty()
                    .then(|| "No connected models were found.".into());
                controls.update_models(window, cx);
                controls.update_efforts(window, cx);
                library.settings.refresh_dialog();
                cx.notify();
            });
        });
        let mut controls = Self {
            fields: Fields {
                model,
                effort,
                message: Some("Checking model availability…".into()),
                effort_available: false,
            },
            options: Vec::new(),
            settings,
            _subscriptions: [model_events, effort_events],
            _load: load,
            cancel,
        };
        controls.update_models(window, cx);
        controls
    }

    fn update_models(&self, window: &mut Window, cx: &mut Context<Library>) {
        let mut choices = vec![Choice {
            label: "Use chat model".into(),
            value: None,
        }];
        choices.extend(self.options.iter().map(|option| Choice {
            label: option.name.clone(),
            value: Some((option.provider.clone(), option.model.clone())),
        }));
        let current = self
            .settings
            .as_ref()
            .map(|settings| (settings.provider.clone(), settings.model.clone()));
        if let Some((provider, model)) = &current
            && !choices.iter().any(|choice| choice.value == current)
        {
            choices.push(Choice {
                label: format!("{provider} · {model}"),
                value: current.clone(),
            });
        }
        self.fields.model.update(cx, |state, cx| {
            state.set_items(choices, window, cx);
            state.set_selected_value(&current, window, cx);
        });
    }

    fn update_efforts(&mut self, window: &mut Window, cx: &mut Context<Library>) {
        let mut choices = vec![Choice {
            label: "Model default".into(),
            value: None,
        }];
        let current = self.settings.as_ref().and_then(|settings| {
            if let Some(option) = self.options.iter().find(|option| {
                option.provider == settings.provider && option.model == settings.model
            }) {
                choices.extend(option.efforts.iter().map(|effort| Choice {
                    label: titles::effort_label(effort),
                    value: Some(effort.clone()),
                }));
            }
            settings.effort.clone()
        });
        if let Some(effort) = &current
            && !choices.iter().any(|choice| choice.value == current)
        {
            choices.push(Choice {
                label: titles::effort_label(effort),
                value: current.clone(),
            });
        }
        self.fields.effort_available = choices.len() > 1;
        self.fields.effort.update(cx, |state, cx| {
            state.set_items(choices, window, cx);
            state.set_selected_value(&current, window, cx);
        });
    }
}

impl Fields {
    pub(super) fn contents(self, palette: Palette, width: Pixels) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .child(text)
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(label("Chat title model"))
            .child(super::settings_select(
                "settings-chat-title-model",
                "Chat title model",
                &self.model,
                palette,
                width,
                false,
            ))
            .when(self.effort_available, |view| {
                view.child(label("Title reasoning effort"))
                    .child(super::settings_select(
                        "settings-chat-title-effort",
                        "Title reasoning effort",
                        &self.effort,
                        palette,
                        width,
                        false,
                    ))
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
    fn change_title_model(&mut self, key: &ModelKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(controls) = &self.settings.title_controls else {
            return;
        };
        if let Some((provider, model)) = key {
            if controls
                .settings
                .as_ref()
                .is_some_and(|settings| &settings.provider == provider && &settings.model == model)
            {
                return;
            }
            let Some(option) = controls
                .options
                .iter()
                .find(|option| &option.provider == provider && &option.model == model)
            else {
                return;
            };
            self.save_title_settings(
                Some(TitleSettings {
                    provider: provider.clone(),
                    model: model.clone(),
                    effort: option.default_effort.clone(),
                }),
                window,
                cx,
            );
        } else {
            self.save_title_settings(None, window, cx);
        }
    }

    fn save_title_settings(
        &mut self,
        settings: Option<TitleSettings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(controls) = &mut self.settings.title_controls else {
            return;
        };
        let profile = &self.settings.profile;
        let result = match &settings {
            Some(settings) => settings.save(profile),
            None => TitleSettings::reset(profile),
        };
        match result {
            Ok(()) => {
                controls.settings = settings;
                controls.fields.message = None;
            }
            Err(error) => {
                controls.fields.message = Some(format!("Couldn’t save the title model. {error}"))
            }
        }
        controls.update_models(window, cx);
        controls.update_efforts(window, cx);
        self.settings.refresh_dialog();
        cx.notify();
    }
}
