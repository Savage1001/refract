use super::{Library, assistant::InstalledProvider};
use gpui::{AnyWindowHandle, AppContext, Context, Task, WeakEntity, Window};
use icu_collator::{
    Collator, CollatorBorrowed, CollatorPreferences,
    options::{CollatorOptions, Strength},
    preferences::CollationNumericOrdering,
};
use icu_locale_core::Locale;
pub(super) use refract_native::assistant_runtime::CatalogError as DiscoveryError;
use refract_native::{
    assistant_preferences::{
        AssistantConnection, AssistantPreferences, load_assistant_preferences,
        save_assistant_preferences, valid_codex_effort,
    },
    assistant_runtime::CatalogModel,
    codex_connection::CodexMode,
    conversation::Provider,
    provider_error::{ProviderError, append_provider_diagnostic},
};
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[path = "model_menu.rs"]
mod menu;
pub(crate) use menu::ModelMenu;
pub(crate) use menu::provider_logo;

const ANTIGRAVITY_SETUP: &str =
    "In Home Settings, choose Sign in with Google under Antigravity connection.";

pub(super) const CHECKING_MODELS: &str = "Checking model availability…";

pub(crate) struct Model {
    pub(super) id: String,
    pub(super) name: String,
    source: Option<String>,
    disambiguator: Option<String>,
    legacy_ids: Vec<String>,
    description: String,
    pub(super) efforts: Vec<String>,
    effort_labels: Vec<(String, String)>,
    pub(super) default_effort: Option<String>,
    is_default: bool,
}

impl Model {
    #[cfg(all(test, feature = "ui-tests"))]
    pub(crate) fn antigravity_title_fixture() -> Self {
        Self {
            id: "gemini-title".into(),
            name: "Gemini Title".into(),
            source: None,
            disambiguator: None,
            legacy_ids: Vec::new(),
            description: String::new(),
            efforts: vec!["low".into(), "high".into()],
            effort_labels: Vec::new(),
            default_effort: Some("low".into()),
            is_default: true,
        }
    }

    fn effort_label(&self, value: &str) -> String {
        self.effort_labels
            .iter()
            .find(|(id, _)| value == id)
            .map_or_else(|| title_case(value), |(_, label)| label.clone())
    }

    fn matches_search(&self, provider: &str, terms: &[&str]) -> bool {
        if terms.is_empty() {
            return true;
        }
        let name = self.name.to_lowercase();
        let text = format!(
            "{name} {} {} {} {provider}",
            self.id,
            self.source.as_deref().unwrap_or_default(),
            self.description,
        )
        .to_lowercase();
        terms.iter().all(|&term| {
            text.contains(term) || {
                let normalized = format_model_name(term);
                !normalized.is_empty() && name.contains(&normalized)
            }
        })
    }
}

struct Catalog {
    options: Result<Vec<Model>, DiscoveryError>,
    preferences: AssistantPreferences,
}

impl Catalog {
    fn models(&self) -> &[Model] {
        self.options.as_deref().unwrap_or_default()
    }

    fn selected(&self) -> Option<&Model> {
        let id = self.preferences.model.as_deref()?;
        self.models().iter().find(|model| model.id == id)
    }

    fn resolve_id(&self, id: &str) -> Option<&Model> {
        if let Some(exact) = self.models().iter().find(|model| model.id == id) {
            return Some(exact);
        }
        let mut aliases = self
            .models()
            .iter()
            .filter(|model| model.legacy_ids.iter().any(|legacy_id| legacy_id == id));
        let model = aliases.next()?;
        aliases.next().is_none().then_some(model)
    }

    fn normalize_preferences(&self) -> Option<(AssistantPreferences, bool)> {
        if self.models().is_empty() {
            return None;
        }
        let model = match self.preferences.model.as_deref() {
            Some(id) => self.resolve_id(id),
            None => self
                .models()
                .iter()
                .find(|model| model.is_default)
                .or_else(|| self.models().first()),
        };
        let mut preferences = self.preferences.clone();
        if let Some(model) = model {
            preferences.model = Some(model.id.clone());
            if preferences
                .reasoning_effort
                .as_ref()
                .is_none_or(|effort| !model.efforts.contains(effort))
            {
                preferences.reasoning_effort = model.default_effort.clone();
            }
        }
        let affects_selection = preferences.model != self.preferences.model
            || preferences.reasoning_effort != self.preferences.reasoning_effort;
        if self
            .models()
            .iter()
            .any(|model| !model.legacy_ids.is_empty())
        {
            let mut seen = HashSet::new();
            preferences.favorites.clear();
            for id in &self.preferences.favorites {
                let canonical = self.resolve_id(id).map_or(id, |model| &model.id);
                if seen.insert(canonical) {
                    preferences.favorites.push(canonical.clone());
                }
            }
        }
        (preferences != self.preferences).then_some((preferences, affects_selection))
    }

    fn send_issue(&self, provider: Provider, settings_unsaved: bool) -> Option<&'static str> {
        if settings_unsaved {
            return Some("Retry saving model settings");
        }
        match &self.options {
            Err(DiscoveryError::Catalog(_))
                if provider == Provider::Codex && self.preferences.model.is_some() =>
            {
                None
            }
            Err(_) => Some(match provider {
                Provider::Codex => "Retry loading Codex models",
                Provider::OpenCode => "Retry loading OpenCode models",
                Provider::Antigravity => "Retry loading Antigravity models",
            }),
            Ok(_) => match self.selected() {
                None => Some(match provider {
                    Provider::Codex => "Choose an available Codex model",
                    Provider::OpenCode => "Choose an available OpenCode model",
                    Provider::Antigravity => "Choose an available Antigravity model",
                }),
                Some(model)
                    if self
                        .preferences
                        .reasoning_effort
                        .as_ref()
                        .is_some_and(|effort| !model.efforts.contains(effort)) =>
                {
                    Some(match provider {
                        Provider::Codex => "Choose an available reasoning effort",
                        Provider::OpenCode => "Choose an available model variant",
                        Provider::Antigravity => "Choose an available thinking level",
                    })
                }
                Some(_) => None,
            },
        }
    }

    fn selection(&self, provider: Provider) -> Option<ModelSelection> {
        Some(ModelSelection {
            model: self.preferences.model.clone()?,
            effort: self.preferences.reasoning_effort.clone(),
            fast_mode: (provider == Provider::Codex)
                .then_some(self.preferences.fast_mode.unwrap_or(false)),
        })
    }
}

pub(super) struct ModelSelection {
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) fast_mode: Option<bool>,
}

struct SaveFailure {
    message: String,
    affects_selection: bool,
    previous: AssistantPreferences,
}

struct ModelLoad {
    signing_in: bool,
    saved_preferences: Option<AssistantPreferences>,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for ModelLoad {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(crate) struct ModelPicker {
    provider: Option<InstalledProvider>,
    kind: Provider,
    mode: AssistantConnection,
    project: PathBuf,
    profile: PathBuf,
    parent: WeakEntity<Library>,
    catalog: Option<Result<Catalog, String>>,
    loading: Option<ModelLoad>,
    save_error: Option<SaveFailure>,
}

impl ModelPicker {
    fn new(
        provider: Option<InstalledProvider>,
        kind: Provider,
        mode: AssistantConnection,
        project: PathBuf,
        profile: PathBuf,
        parent: WeakEntity<Library>,
    ) -> Self {
        Self {
            provider,
            kind,
            mode,
            project,
            profile,
            parent,
            catalog: None,
            loading: None,
            save_error: None,
        }
    }

    pub(crate) fn title_catalog(
        provider: Provider,
        mode: AssistantConnection,
        models: Vec<Model>,
        profile: &Path,
        selected: Option<&super::titles::TitleSettings>,
        cx: &mut Context<Library>,
    ) -> gpui::Entity<Self> {
        let mut picker = Self::new(
            None,
            provider,
            mode,
            PathBuf::new(),
            profile.to_path_buf(),
            cx.weak_entity(),
        );
        picker.catalog = Some(Ok(Catalog {
            options: Ok(models),
            preferences: load_assistant_preferences(profile, mode).unwrap_or_default(),
        }));
        picker.set_title_selection(selected);
        cx.new(|_| picker)
    }

    pub(crate) fn set_title_selection(&mut self, selected: Option<&super::titles::TitleSettings>) {
        if let Some(Ok(catalog)) = &mut self.catalog {
            let selected = selected.filter(|selection| selection.provider == self.kind.as_str());
            catalog.preferences.model = selected.map(|selection| selection.model.clone());
            catalog.preferences.reasoning_effort =
                selected.and_then(|selection| selection.effort.clone());
        }
    }

    pub(crate) fn title_label(&self) -> Option<String> {
        Some(self.catalog()?.selected()?.name.clone())
    }

    pub(super) fn load(&mut self, cx: &mut Context<Self>) {
        self.load_catalog(None, cx);
    }

    fn load_catalog(&mut self, sign_in_window: Option<AnyWindowHandle>, cx: &mut Context<Self>) {
        if self.loading.is_some() {
            return;
        }
        let sign_in_with_google = sign_in_window.is_some();
        let signed_in = sign_in_window.and_then(|window| {
            self.parent
                .upgrade()?
                .read(cx)
                .refresh_tabs_on_provider_sign_in(Provider::Antigravity, window, cx)
        });
        let provider = self.provider.clone();
        let mode = self.mode;
        let project = self.project.clone();
        let profile = self.profile.clone();
        let preferences = self.catalog().map(|catalog| catalog.preferences.clone());
        let provider_name = self.kind.as_str();
        let cancel = Arc::new(AtomicBool::new(false));
        let job_cancel = cancel.clone();
        let checkout = cx.background_executor().spawn(async move {
            let preferences = preferences
                .map_or_else(|| load_assistant_preferences(&profile, mode), Ok)
                .map_err(|error| format!("Couldn’t load model preferences. {error}"))?;
            let options = provider.as_ref().map_or_else(
                || {
                    Err(DiscoveryError::Connection(ProviderError::other(
                        if mode == AssistantConnection::Antigravity {
                            ANTIGRAVITY_SETUP
                        } else {
                            "Install and authenticate this provider to use it."
                        },
                    )))
                },
                |provider| {
                    if sign_in_with_google && let InstalledProvider::Antigravity(cli) = provider {
                        cli.sign_in_with_google(&project, &job_cancel)
                            .map_err(DiscoveryError::Connection)?;
                        if let Some(signed_in) = &signed_in {
                            let _ = signed_in.try_send(());
                        }
                    }
                    load_models(provider, &project, &job_cancel)
                },
            );
            if let Err(DiscoveryError::Catalog(error)) = &options
                && error.diagnostics().is_some()
            {
                let _ = append_provider_diagnostic(&profile, provider_name, error);
            }
            Ok(Catalog {
                options,
                preferences,
            })
        });
        let task = cx.spawn(async move |picker, cx| {
            let mut result = checkout.await;
            let _ = picker.update(cx, |picker, cx| {
                if let Some(load) = picker.loading.as_mut()
                    && let Some(saved) = load.saved_preferences.take()
                    && let Ok(catalog) = &mut result
                {
                    catalog.preferences = saved;
                }
                picker.loading = None;
                picker.catalog = Some(result);
                if let Some((preferences, affects_selection)) =
                    picker.catalog().and_then(Catalog::normalize_preferences)
                {
                    picker.save(preferences, affects_selection, cx);
                }
                picker.update_parent(cx);
            });
        });
        self.loading = Some(ModelLoad {
            signing_in: sign_in_with_google,
            saved_preferences: None,
            cancel,
            _task: task,
        });
        cx.notify();
    }

    fn catalog(&self) -> Option<&Catalog> {
        self.catalog.as_ref().and_then(|state| state.as_ref().ok())
    }

    fn update_parent(&self, cx: &mut Context<Self>) {
        cx.notify();
        let _ = self
            .parent
            .update(cx, |library, cx| library.notify_model_picker_changed(cx));
    }

    fn choose(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        if self.loading.is_some() {
            return false;
        }
        let Some(catalog) = self.catalog() else {
            return false;
        };
        let Some(model) = catalog.models().iter().find(|model| model.id == id) else {
            return false;
        };
        if catalog.preferences.model.as_deref() != Some(id) {
            let mut next = catalog.preferences.clone();
            next.model = Some(id.into());
            next.reasoning_effort = model.default_effort.clone();
            self.save(next, true, cx);
        }
        true
    }

    fn set_favorite(&mut self, id: &str, favorite: bool, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog() else {
            return;
        };
        let mut next = catalog.preferences.clone();
        match (
            favorite,
            next.favorites.iter().position(|value| value == id),
        ) {
            (false, Some(index)) => {
                next.favorites.remove(index);
            }
            (true, None) if catalog.models().iter().any(|model| model.id == id) => {
                next.favorites.push(id.to_owned());
            }
            _ => return,
        }
        self.save(next, false, cx);
    }

    fn choose_effort(&mut self, effort: &str, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog().filter(|catalog| {
            catalog
                .selected()
                .is_some_and(|model| model.efforts.iter().any(|candidate| candidate == effort))
        }) else {
            return;
        };
        if catalog.preferences.reasoning_effort.as_deref() == Some(effort) {
            return;
        }
        let mut next = catalog.preferences.clone();
        next.reasoning_effort = Some(effort.into());
        self.save(next, true, cx);
    }

    fn set_fast_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog() else {
            return;
        };
        if catalog.preferences.fast_mode.unwrap_or_default() == enabled {
            return;
        }
        let mut next = catalog.preferences.clone();
        next.fast_mode = Some(enabled);
        self.save(next, true, cx);
    }

    fn save(
        &mut self,
        preferences: AssistantPreferences,
        affects_selection: bool,
        cx: &mut Context<Self>,
    ) {
        let source = cx.entity();
        if self.loading.is_some()
            || self
                .parent
                .read_with(cx, |parent, app| {
                    parent.selection.as_ref().is_none_or(|selection| {
                        let pane = selection.conversation.read(app);
                        pane.running.is_some() || pane.models.get(&self.kind) != Some(&source)
                    })
                })
                .unwrap_or(true)
        {
            return;
        }
        let Some(Ok(catalog)) = &mut self.catalog else {
            return;
        };
        let previous = self.save_error.as_ref().map_or_else(
            || catalog.preferences.clone(),
            |error| error.previous.clone(),
        );
        let affects_selection = affects_selection
            || self
                .save_error
                .as_ref()
                .is_some_and(|error| error.affects_selection);
        match load_assistant_preferences(&self.profile, self.mode).and_then(|mut current| {
            apply_preference_changes(&mut current, &previous, &preferences);
            save_assistant_preferences(&self.profile, self.mode, &current)?;
            Ok(current)
        }) {
            Ok(saved) => {
                catalog.preferences = saved.clone();
                self.save_error = None;
                let _ = self.parent.update(cx, |library, cx| {
                    library.sync_open_tabs_model_preferences(self.mode, saved, cx);
                });
            }
            Err(error) => {
                catalog.preferences = preferences;
                self.save_error = Some(SaveFailure {
                    message: format!("Couldn’t save model preferences. {error}"),
                    affects_selection,
                    previous,
                });
            }
        }
        self.update_parent(cx);
    }

    fn label(&self) -> String {
        match self.catalog.as_ref() {
            None => menu::provider_label(self.kind).into(),
            Some(Err(_)) => "Preferences unavailable".into(),
            Some(Ok(catalog)) => {
                if self.account_setup_required() {
                    return "Sign in".into();
                }
                if let Some(model) = catalog.selected() {
                    model.name.clone()
                } else if let Some(model) = &catalog.preferences.model {
                    let name = format_model_name(model.rsplit('/').next().unwrap_or(model));
                    format!("{name} (unavailable)")
                } else if catalog.options.is_err() {
                    "Models unavailable".into()
                } else {
                    "Choose a model".into()
                }
            }
        }
    }

    fn account_setup_required(&self) -> bool {
        self.catalog()
            .and_then(|catalog| catalog.options.as_ref().err())
            .is_some_and(|error| Self::needs_account_setup(self.mode, error))
    }

    fn needs_account_setup(mode: AssistantConnection, error: &DiscoveryError) -> bool {
        matches!(
            mode,
            AssistantConnection::CodexAccount | AssistantConnection::Antigravity
        ) && error.is_auth_required()
    }

    pub(super) fn send_issue(&self) -> Option<&'static str> {
        if self.loading.is_some() {
            return Some(CHECKING_MODELS);
        }
        match self.catalog.as_ref() {
            None => Some(CHECKING_MODELS),
            Some(Err(_)) => Some("Retry loading model preferences"),
            Some(Ok(catalog)) => catalog.send_issue(
                self.kind,
                self.save_error
                    .as_ref()
                    .is_some_and(|error| error.affects_selection),
            ),
        }
    }

    pub(super) fn selection(&self) -> Option<ModelSelection> {
        if self.send_issue().is_some() {
            return None;
        }
        self.catalog()?.selection(self.kind)
    }
}

fn apply_preference_changes(
    current: &mut AssistantPreferences,
    previous: &AssistantPreferences,
    edited: &AssistantPreferences,
) {
    if previous.model != edited.model {
        current.model.clone_from(&edited.model);
        current
            .reasoning_effort
            .clone_from(&edited.reasoning_effort);
    } else if previous.reasoning_effort != edited.reasoning_effort
        && current.model == previous.model
    {
        current
            .reasoning_effort
            .clone_from(&edited.reasoning_effort);
    }
    if previous.fast_mode != edited.fast_mode {
        current.fast_mode = edited.fast_mode;
    }
    current
        .favorites
        .retain(|id| !previous.favorites.contains(id) || edited.favorites.contains(id));
    for id in edited
        .favorites
        .iter()
        .filter(|id| !previous.favorites.contains(id))
    {
        if !current.favorites.contains(id) {
            current.favorites.push(id.clone());
        }
    }
}

/// Merge preferences saved by another tab into this picker's local state.
///
/// A pending selection-affecting failure keeps the local selection (`None`).
/// A favorites-only failure adopts the saved selection while rebasing the
/// retryable favorites diff onto `saved`; the rebased `previous` is returned
/// so a later retry reapplies only that favorites diff.
fn merge_synced_preferences(
    saved: &AssistantPreferences,
    local: &AssistantPreferences,
    pending: Option<&SaveFailure>,
) -> Option<(AssistantPreferences, Option<AssistantPreferences>)> {
    let Some(error) = pending else {
        return Some((saved.clone(), None));
    };
    if error.affects_selection {
        return None;
    }
    let mut merged = saved.clone();
    apply_preference_changes(&mut merged, &error.previous, local);
    Some((merged, Some(saved.clone())))
}

pub(super) fn load_models(
    provider: &InstalledProvider,
    project: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<Model>, DiscoveryError> {
    let prepared = provider
        .prepare(cancel)
        .map_err(DiscoveryError::Connection)?;
    let catalog = prepared.runtime().discover_models(project, cancel)?;
    Ok(match provider.kind() {
        Provider::Codex => {
            let mut models = codex_models(catalog);
            distinguish_names(&mut models);
            models
        }
        Provider::OpenCode => open_code_models(catalog),
        Provider::Antigravity => catalog
            .into_iter()
            .map(|model| Model {
                id: model.id,
                name: model.display_name,
                source: None,
                disambiguator: None,
                legacy_ids: Vec::new(),
                description: model.description,
                default_effort: model
                    .default_effort
                    .filter(|current| model.efforts.contains(current)),
                efforts: model.efforts,
                effort_labels: model.effort_labels,
                is_default: model.is_default,
            })
            .collect(),
    })
}

fn codex_models(catalog: Vec<CatalogModel>) -> Vec<Model> {
    let mut positions = HashMap::new();
    let mut models: Vec<Model> = Vec::new();
    for model in catalog {
        let legacy_id = (model.id != model.canonical_id).then_some(model.id);
        if let Some(&position) = positions.get(&model.canonical_id) {
            let existing: &mut Model = &mut models[position];
            existing.legacy_ids.extend(legacy_id);
            existing.is_default |= model.is_default;
            continue;
        }
        positions.insert(model.canonical_id.clone(), models.len());
        let efforts: Vec<_> = model
            .efforts
            .into_iter()
            .filter(|effort| valid_codex_effort(effort))
            .collect();
        let default_effort = preferred_effort(&efforts, model.default_effort.as_deref());
        models.push(Model {
            id: model.canonical_id,
            name: format_model_name(&model.display_name),
            source: None,
            disambiguator: None,
            legacy_ids: legacy_id.into_iter().collect(),
            description: model.description,
            default_effort,
            efforts,
            effort_labels: model.effort_labels,
            is_default: model.is_default,
        });
    }
    models
}

fn format_model_name(name: &str) -> String {
    static DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-+").unwrap());
    DASHES.replace_all(name, " ").trim().to_owned()
}

fn open_code_source(id: &str) -> String {
    let prefix = id.split('/').next().unwrap_or(id);
    match prefix.to_ascii_lowercase().as_str() {
        "opencode" => "OpenCode",
        "lmstudio" => "LM Studio",
        "anthropic" => "Anthropic",
        "openai" => "OpenAI",
        "openrouter" => "OpenRouter",
        "google" => "Google",
        _ => prefix,
    }
    .to_owned()
}

fn open_code_models(catalog: Vec<CatalogModel>) -> Vec<Model> {
    let mut models: Vec<_> = catalog
        .into_iter()
        .map(|model| Model {
            name: format_model_name(&model.display_name),
            source: Some(open_code_source(&model.id)),
            disambiguator: None,
            legacy_ids: Vec::new(),
            id: model.id,
            description: String::new(),
            default_effort: preferred_effort(&model.efforts, None),
            efforts: model.efforts,
            effort_labels: model.effort_labels,
            is_default: false,
        })
        .collect();
    let locale = sys_locale::get_locale()
        .and_then(|locale| locale.parse::<Locale>().ok())
        .unwrap_or(Locale::UNKNOWN);
    let collator = model_collator(&locale);
    let compare = |left: &str, right: &str| {
        collator
            .as_ref()
            .map_or_else(|| left.cmp(right), |collator| collator.compare(left, right))
    };
    // Rank the initial selection by descending version, then by label.
    if let Some(model) = models.iter_mut().min_by(|left, right| {
        compare(model_version(right), model_version(left))
            .then_with(|| compare(&left.name, &right.name))
    }) {
        model.is_default = true;
    }
    models.sort_by(|left, right| {
        compare(&left.name, &right.name).then_with(|| compare(&left.id, &right.id))
    });
    distinguish_names(&mut models);
    models
}

fn model_collator(locale: &Locale) -> Option<CollatorBorrowed<'static>> {
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Primary);
    let numeric = |mut preferences: CollatorPreferences| {
        preferences.numeric_ordering = Some(CollationNumericOrdering::True);
        Collator::try_new(preferences, options)
    };
    numeric(locale.into())
        .or_else(|_| numeric(CollatorPreferences::default()))
        .ok()
}

fn model_version(model: &Model) -> &str {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(?:\.[0-9]+)*").unwrap());
    VERSION
        .find(&model.name)
        .or_else(|| VERSION.find(&model.id))
        .map_or("0", |version| version.as_str())
}

fn distinguish_names(models: &mut [Model]) {
    let mut names = HashMap::new();
    let mut sources = HashMap::new();
    for model in models.iter() {
        *names.entry(model.name.clone()).or_insert(0usize) += 1;
        if let Some(source) = &model.source {
            *sources
                .entry((model.name.clone(), source.clone()))
                .or_insert(0usize) += 1;
        }
    }
    for model in models {
        if names[&model.name] > 1 {
            let source = model
                .source
                .as_ref()
                .filter(|source| sources[&(model.name.clone(), (*source).clone())] == 1);
            model.disambiguator = Some(source.unwrap_or(&model.id).clone());
        }
    }
}

fn preferred_effort(efforts: &[String], default: Option<&str>) -> Option<String> {
    let advertised = |name: &str| efforts.iter().find(|effort| effort.as_str() == name);
    advertised("low")
        .or_else(|| default.and_then(advertised))
        .or_else(|| {
            ["none", "minimal", "medium", "high", "xhigh", "max", "ultra"]
                .into_iter()
                .find_map(advertised)
        })
        .or_else(|| efforts.first())
        .cloned()
}

impl Library {
    fn notify_model_picker_changed(&self, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let pane = &selection.conversation;
            let menu = pane
                .read(cx)
                .model_menu
                .as_ref()
                .map(|menu| menu.entity_id());
            if let Some(menu) = menu {
                gpui::App::notify(cx, menu);
            }
            gpui::App::notify(cx, pane.entity_id());
        }
        cx.notify();
    }

    pub(crate) fn sync_model_preferences(
        &self,
        mode: AssistantConnection,
        saved: &AssistantPreferences,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.selection.as_ref().and_then(|selection| {
            selection
                .conversation
                .read(cx)
                .models
                .values()
                .find(|picker| picker.read(cx).mode == mode)
                .cloned()
        }) else {
            return;
        };
        picker.update(cx, |picker, cx| {
            // A pending selection change stays local (and unsendable) until
            // its save succeeds or is retried onto the latest preferences.
            if picker
                .save_error
                .as_ref()
                .is_some_and(|error| error.affects_selection)
            {
                return;
            }
            let local = picker
                .catalog
                .as_ref()
                .and_then(|catalog| catalog.as_ref().ok())
                .map(|catalog| catalog.preferences.clone());
            let (merged, rebased_previous) = match local {
                Some(local) => {
                    match merge_synced_preferences(saved, &local, picker.save_error.as_ref()) {
                        Some(merged) => merged,
                        None => return,
                    }
                }
                None => (saved.clone(), None),
            };
            if let Some(load) = &mut picker.loading {
                load.saved_preferences = Some(merged.clone());
            }
            if let (Some(previous), Some(error)) = (rebased_previous, &mut picker.save_error) {
                error.previous = previous;
            }
            if let Some(Ok(catalog)) = &mut picker.catalog {
                catalog.preferences = merged;
                cx.notify();
            }
        });
        self.notify_model_picker_changed(cx);
    }

    pub(crate) fn refresh_provider_models(
        &mut self,
        changed: Provider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Rediscover providers and rebuild the catalog for the changed connection.
        self.invalidate_warm_process();
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let sequence = self.project_open_sequence;
        let generation = pane_entity.update(cx, |pane, cx| {
            pane.providers_generation = pane.providers_generation.wrapping_add(1);
            let generation = pane.providers_generation;
            pane.providers_loaded = false;
            pane.providers.retain(|provider| provider.kind() != changed);
            pane.models.remove(&changed);
            cx.notify();
            generation
        });
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let account = self.settings.account.service();
        let profile = self.profile.dir().to_path_buf();
        let load = cx.background_executor().spawn(async move {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            let providers = super::installed_providers(&profile, account);
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let providers = super::installed_providers(&profile);
            providers
        });
        cx.spawn_in(window, async move |library, cx| {
            let providers = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                if library.project_open_sequence != sequence {
                    return;
                }
                let applied = pane_entity.update(cx, |pane, cx| {
                    if pane.providers_generation != generation {
                        return false;
                    }
                    pane.providers = providers;
                    pane.providers_loaded = true;
                    // Invalidate conversation loads captured after this
                    // refresh started: their provider snapshots may
                    // predate this discovery, and the generation check
                    // in the conversation load must not let them
                    // overwrite the refreshed providers when they finish.
                    pane.providers_generation = pane.providers_generation.wrapping_add(1);
                    pane.models.remove(&changed);
                    cx.notify();
                    true
                });
                if applied {
                    library.invalidate_warm_process();
                    if cfg!(not(all(test, feature = "ui-tests"))) {
                        library.prepare_model_picker(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn prepare_model_picker(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(kind) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.conversation.read(cx).provider)
        {
            self.prepare_model_catalog(kind, cx);
        }
    }

    fn prepare_model_catalog(&mut self, kind: Provider, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let existing = pane_entity.read(cx).models.get(&kind).cloned();
        if let Some(picker) = existing {
            if picker.read(cx).catalog.is_none() {
                picker.update(cx, |picker, cx| picker.load(cx));
            }
            return;
        }
        let pane = pane_entity.read(cx);
        let provider = pane
            .providers
            .iter()
            .find(|provider| provider.kind() == kind)
            .cloned();
        let profile = self.profile.dir().to_path_buf();
        let workspace = self.projects_dir.join(&selection.project.id);
        let parent = cx.weak_entity();
        let mode = provider.as_ref().map_or_else(
            || match kind {
                Provider::OpenCode => AssistantConnection::OpenCode,
                Provider::Antigravity => AssistantConnection::Antigravity,
                Provider::Codex if CodexMode::load(&profile) == CodexMode::Account => {
                    AssistantConnection::CodexAccount
                }
                Provider::Codex => AssistantConnection::CodexCli,
            },
            InstalledProvider::mode,
        );
        let picker =
            cx.new(|_| ModelPicker::new(provider, kind, mode, workspace, profile.clone(), parent));
        pane_entity.update(cx, |pane, _| pane.models.insert(kind, picker.clone()));
        picker.update(cx, |picker, cx| picker.load(cx));
        cx.notify();
    }
}

pub(crate) fn title_case(value: &str) -> String {
    if value == "xhigh" {
        return "Extra high".into();
    }
    let value = value.replace(['-', '_'], " ");
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    first.to_uppercase().chain(characters).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_a_stale_model_picker_preserves_other_tabs_preferences() {
        let previous = AssistantPreferences {
            model: Some("first".into()),
            reasoning_effort: Some("low".into()),
            favorites: vec!["old-favorite".into()],
            ..Default::default()
        };
        let mut current = AssistantPreferences {
            model: Some("second".into()),
            reasoning_effort: Some("high".into()),
            favorites: vec!["old-favorite".into(), "other-tab".into()],
            ..previous.clone()
        };
        let edited = AssistantPreferences {
            reasoning_effort: Some("medium".into()),
            favorites: vec!["this-tab".into()],
            ..previous.clone()
        };
        apply_preference_changes(&mut current, &previous, &edited);
        assert_eq!(current.model.as_deref(), Some("second"));
        assert_eq!(current.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(current.favorites, ["other-tab", "this-tab"]);
    }

    fn catalog(model: Option<&str>, effort: Option<&str>) -> Catalog {
        Catalog {
            options: Ok(vec![Model {
                id: "gpt-example".into(),
                name: "GPT Example".into(),
                source: None,
                disambiguator: None,
                legacy_ids: Vec::new(),
                description: String::new(),
                efforts: vec!["low".into(), "high".into()],
                effort_labels: Vec::new(),
                default_effort: Some("low".into()),
                is_default: true,
            }]),
            preferences: AssistantPreferences {
                model: model.map(str::to_owned),
                reasoning_effort: effort.map(str::to_owned),
                ..AssistantPreferences::default()
            },
        }
    }

    #[test]
    fn chooses_the_reference_effort_order_and_labels() {
        let supported = vec!["high".to_owned(), "low".to_owned(), "medium".to_owned()];
        assert_eq!(
            preferred_effort(&supported, Some("high")).as_deref(),
            Some("low")
        );
        assert_eq!(
            preferred_effort(&supported[..1], Some("unknown")).as_deref(),
            Some("high")
        );
        assert_eq!(preferred_effort(&[], None), None);
        assert_eq!(title_case("xhigh"), "Extra high");
        assert_eq!(title_case("extra_deep"), "Extra deep");
    }

    #[test]
    fn open_code_catalog_orders_labels_and_prefers_the_highest_advertised_version() {
        let record = |id: &str, name: &str| CatalogModel {
            id: id.into(),
            canonical_id: id.into(),
            display_name: name.into(),
            efforts: vec!["high".into(), "low".into()],
            effort_labels: Vec::new(),
            description: String::new(),
            default_effort: None,
            is_default: false,
        };
        let models = open_code_models(vec![
            record("openrouter/example-4.9", "Example-4.9"),
            record("lmstudio/example-4.10", "Example--4.10"),
            record("openai/example-4.10", "Example-4.10"),
            record("openai/other-4.10", "Example-4.10"),
        ]);
        assert_eq!(models[0].name, "Example 4.9");
        assert_eq!(models[1].name, "Example 4.10");
        let local = models
            .iter()
            .find(|model| model.id.starts_with("lmstudio/"))
            .unwrap();
        assert!(local.is_default);
        assert_eq!(local.disambiguator.as_deref(), Some("LM Studio"));
        assert!(local.matches_search("OpenCode", &["opencode", "example--4.10", "studio"]));
        assert!(!local.matches_search("OpenCode", &["example", "openai"]));
        let hosted = models
            .iter()
            .find(|model| model.id == "openai/example-4.10")
            .unwrap();
        assert_eq!(hosted.disambiguator.as_deref(), Some("openai/example-4.10"));
    }

    #[test]
    fn normalizes_an_unset_selection_and_uses_the_same_effort_for_turns() {
        let mut catalog = catalog(None, Some("medium"));
        let (normalized, selection_changed) = catalog.normalize_preferences().unwrap();
        assert!(selection_changed);
        catalog.preferences = normalized;
        assert!(catalog.normalize_preferences().is_none());
        assert_eq!(catalog.send_issue(Provider::Codex, false), None);
        let selection = catalog.selection(Provider::Codex).unwrap();
        assert_eq!(catalog.selected().unwrap().id, selection.model);
        assert_eq!(selection.effort.as_deref(), Some("low"));
        assert_eq!(selection.fast_mode, Some(false));

        catalog.preferences.fast_mode = Some(true);
        catalog.preferences.reasoning_effort = Some("high".into());
        assert!(catalog.normalize_preferences().is_none());
        let selection = catalog.selection(Provider::Codex).unwrap();
        assert_eq!(selection.effort.as_deref(), Some("high"));
        assert_eq!(selection.fast_mode, Some(true));
    }

    #[test]
    fn blocks_unavailable_models_efforts_and_unsaved_settings() {
        let mut catalog = catalog(Some("removed"), Some("medium"));
        assert!(catalog.normalize_preferences().is_none());
        assert_eq!(
            catalog.send_issue(Provider::Codex, false),
            Some("Choose an available Codex model")
        );
        catalog.preferences.model = Some("gpt-example".into());
        assert_eq!(
            catalog.send_issue(Provider::Codex, false),
            Some("Choose an available reasoning effort")
        );
        assert_eq!(
            catalog.send_issue(Provider::OpenCode, false),
            Some("Choose an available model variant")
        );

        catalog.preferences = catalog.normalize_preferences().unwrap().0;
        assert_eq!(
            catalog.send_issue(Provider::Codex, true),
            Some("Retry saving model settings")
        );
        assert_eq!(catalog.send_issue(Provider::Codex, false), None);

        catalog.options = Ok(Vec::new());
        assert_eq!(
            catalog.send_issue(Provider::OpenCode, false),
            Some("Choose an available OpenCode model")
        );
    }

    #[test]
    fn allows_saved_codex_selections_only_on_catalog_discovery_failure() {
        let mut catalog = catalog(Some("gpt-example"), Some("high"));
        catalog.options = Err(DiscoveryError::Catalog(ProviderError::protocol(
            "Discovery failed",
        )));
        assert_eq!(catalog.send_issue(Provider::Codex, false), None);
        let selection = catalog.selection(Provider::Codex).unwrap();
        assert_eq!(selection.model, "gpt-example");
        assert_eq!(selection.effort.as_deref(), Some("high"));
        assert_eq!(
            catalog.send_issue(Provider::OpenCode, false),
            Some("Retry loading OpenCode models")
        );
        catalog.options = Err(DiscoveryError::Connection(ProviderError::other(
            "Account setup failed",
        )));
        assert_eq!(
            catalog.send_issue(Provider::Codex, false),
            Some("Retry loading Codex models")
        );
        catalog.options = Err(DiscoveryError::Catalog(ProviderError::protocol(
            "Discovery failed",
        )));
        catalog.preferences.model = None;
        assert_eq!(
            catalog.send_issue(Provider::Codex, false),
            Some("Retry loading Codex models")
        );
    }

    #[test]
    fn account_setup_cta_is_driven_by_error_kind_not_message_text() {
        // A reworded setup message is still detected through its typed kind.
        let reworded = DiscoveryError::Connection(ProviderError::auth_required(
            "Completely reworded setup problem",
        ));
        assert!(ModelPicker::needs_account_setup(
            AssistantConnection::CodexAccount,
            &reworded
        ));
        assert!(!ModelPicker::needs_account_setup(
            AssistantConnection::CodexCli,
            &reworded
        ));
        assert!(!ModelPicker::needs_account_setup(
            AssistantConnection::OpenCode,
            &reworded
        ));
        // The old sign-in wording on a non-auth error no longer triggers it.
        let old_text = DiscoveryError::Connection(ProviderError::protocol(
            "Sign in with ChatGPT in Refract Settings.",
        ));
        assert!(!ModelPicker::needs_account_setup(
            AssistantConnection::CodexAccount,
            &old_text
        ));
        // Catalog failures are not setup prompts, whatever their kind.
        let catalog = DiscoveryError::Catalog(ProviderError::auth_required(
            "Sign in with ChatGPT in Refract Settings.",
        ));
        assert!(!ModelPicker::needs_account_setup(
            AssistantConnection::CodexAccount,
            &catalog
        ));
    }

    #[test]
    fn uses_the_same_canonical_codex_ids_as_saved_preferences() {
        let record = |id: &str, canonical_id: &str| CatalogModel {
            id: id.into(),
            canonical_id: canonical_id.into(),
            display_name: canonical_id.into(),
            description: String::new(),
            efforts: vec!["high".into()],
            effort_labels: Vec::new(),
            default_effort: Some("high".into()),
            is_default: false,
        };
        let models = codex_models(vec![
            record("listing-1", "gpt-example"),
            record("listing-2", "gpt-example"),
            record("gpt-example", "other-model"),
        ]);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].legacy_ids, ["listing-1", "listing-2"]);
        let mut catalog = Catalog {
            options: Ok(models),
            preferences: serde_json::from_str(
                r#"{"model":"gpt-example","reasoningEffort":"high","favorites":["gpt-example"]}"#,
            )
            .unwrap(),
        };
        assert!(catalog.normalize_preferences().is_none());
        assert_eq!(catalog.send_issue(Provider::Codex, false), None);
        assert_eq!(
            catalog.selection(Provider::Codex).unwrap().model,
            "gpt-example"
        );

        catalog.preferences.model = Some("listing-2".into());
        catalog.preferences.favorites = ["retired", "listing-1", "gpt-example", "listing-2"]
            .map(str::to_owned)
            .to_vec();
        let (normalized, selection_changed) = catalog.normalize_preferences().unwrap();
        assert!(selection_changed);
        assert_eq!(normalized.model.as_deref(), Some("gpt-example"));
        assert_eq!(normalized.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(normalized.favorites, ["retired", "gpt-example"]);

        catalog.preferences.model = normalized.model;
        let (favorites_only, selection_changed) = catalog.normalize_preferences().unwrap();
        assert!(!selection_changed);
        assert_eq!(favorites_only.favorites, ["retired", "gpt-example"]);
    }

    #[test]
    fn favorites_only_failure_syncs_selection_and_rebases_retryable_favorites() {
        // Tab B: base state, then a favorites-only edit whose save fails.
        let previous = AssistantPreferences {
            model: Some("old-model".into()),
            reasoning_effort: Some("low".into()),
            favorites: vec!["keep".into(), "drop".into()],
            ..Default::default()
        };
        let local = AssistantPreferences {
            favorites: vec!["keep".into(), "retry-me".into()],
            ..previous.clone()
        };
        let pending = SaveFailure {
            message: "write failed".into(),
            affects_selection: false,
            previous: previous.clone(),
        };
        // Tab A then saves a new model/effort and adds a favorite.
        let saved = AssistantPreferences {
            model: Some("gpt-example".into()),
            reasoning_effort: Some("high".into()),
            favorites: vec!["keep".into(), "drop".into(), "from-a".into()],
            fast_mode: Some(true),
        };

        let (merged, rebased) = merge_synced_preferences(&saved, &local, Some(&pending)).unwrap();
        assert_eq!(merged.model.as_deref(), Some("gpt-example"));
        assert_eq!(merged.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(merged.fast_mode, Some(true));
        assert_eq!(merged.favorites, ["keep", "from-a", "retry-me"]);
        assert_eq!(rebased.as_ref(), Some(&saved));

        // Sending now uses tab A's selection, not tab B's stale one.
        let mut catalog = catalog(Some("old-model"), Some("low"));
        catalog.preferences = merged.clone();
        assert_eq!(
            catalog.send_issue(Provider::Codex, pending.affects_selection),
            None
        );
        assert_eq!(
            catalog.selection(Provider::Codex).unwrap().model,
            "gpt-example"
        );

        // Retrying writes only the rebased favorites diff onto the saved state.
        let mut disk = saved.clone();
        apply_preference_changes(&mut disk, rebased.as_ref().unwrap(), &merged);
        assert_eq!(disk.model.as_deref(), Some("gpt-example"));
        assert_eq!(disk.favorites, ["keep", "from-a", "retry-me"]);

        // A pending selection change is not overwritten by another tab...
        let selection_pending = SaveFailure {
            message: "write failed".into(),
            affects_selection: true,
            previous: previous.clone(),
        };
        assert!(merge_synced_preferences(&saved, &local, Some(&selection_pending)).is_none());
        // ...and with no pending failure the saved preferences apply as-is.
        assert_eq!(
            merge_synced_preferences(&saved, &local, None),
            Some((saved.clone(), None))
        );
    }

    #[cfg(feature = "ui-tests")]
    #[gpui::test]
    fn provider_refresh_invalidates_conversation_loads_captured_mid_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use crate::{Root, initialize_app};
        use gpui::px;
        use refract_native::{conversation::create_conversation, create_project};

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let chat = create_conversation(&projects, &project).unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();

        // Start an account-driven provider refresh, then capture a
        // conversation load while it is still in flight. The load
        // snapshots the refresh's starting generation, so only a bump
        // when the refresh applies keeps its (possibly older) provider
        // snapshot from overwriting the refreshed providers.
        let (pane, refreshing_generation) = cx.update(|window, app| {
            library.update(app, |view, cx| {
                let pane = view.selection.as_ref().unwrap().conversation.clone();
                view.refresh_provider_models(Provider::Codex, window, cx);
                let generation = pane.read(cx).providers_generation;
                assert!(!pane.read(cx).providers_loaded);
                view.load_project_conversation(chat.clone(), window, cx);
                (pane, generation)
            })
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let pane = pane.read(app);
            assert!(pane.providers_loaded);
            assert!(
                pane.providers_generation > refreshing_generation,
                "applying the provider refresh must invalidate \
                 conversation loads captured mid-refresh"
            );
        });
    }
}
