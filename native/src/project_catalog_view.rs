use super::{
    Library, Palette,
    project_drag::{ProjectDropPreview, ProjectLanding, ProjectLift},
    project_folders_view::{
        FolderDragState, FolderLanding, FolderLift, ProjectFolderSlide, ProjectFolders,
    },
    vertically_lifted_card::CardPosition,
};
use gpui::{
    Bounds, Context, Entity, Pixels, SharedString, Subscription, Task, Window, div, prelude::*, px,
    rgb,
};
use gpui_component::{
    Icon, Sizable, Size,
    select::{Select, SelectEvent, SelectItem, SelectState},
};
use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;
use refract_native::{
    Project,
    project_catalog::{LibraryPreferences, ProjectSort, latest_edits, visible_indices},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

#[derive(Clone, Copy)]
struct SortChoice(ProjectSort);

impl SelectItem for SortChoice {
    type Value = ProjectSort;

    fn title(&self) -> SharedString {
        match self.0 {
            ProjectSort::Newest => "Newest first",
            ProjectSort::Oldest => "Oldest first",
            ProjectSort::Name => "Name",
            ProjectSort::Edited => "Recently edited",
        }
        .into()
    }

    fn value(&self) -> &ProjectSort {
        &self.0
    }
}

pub(super) struct ProjectCatalogView {
    preferences: LibraryPreferences,
    pub(super) folders: ProjectFolders,
    pub(super) expanded_folders: std::collections::HashSet<String>,
    pub(super) folder_grab_y: Pixels,
    pub(super) project_landing: Option<ProjectLanding>,
    pub(super) project_lift: Weak<ProjectLift>,
    pub(super) project_drop_area: Rc<Cell<Bounds<Pixels>>>,
    pub(super) project_drop_slot: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(super) folder_landing: Option<FolderLanding>,
    pub(super) folder_lift: Weak<FolderLift>,
    pub(super) folder_headers: Rc<RefCell<BTreeMap<String, Bounds<Pixels>>>>,
    pub(super) folder_bounds: Rc<RefCell<BTreeMap<String, Bounds<Pixels>>>>,
    pub(super) folder_positions: RefCell<HashMap<String, Rc<Cell<Option<CardPosition>>>>>,
    pub(super) folder_motion_scope: Option<Option<String>>,
    pub(super) folder_slides: RefCell<HashMap<String, ProjectFolderSlide>>,
    path: PathBuf,
    sort: Entity<SelectState<Vec<SortChoice>>>,
    edits: HashMap<String, SystemTime>,
    edit_scan: Option<EditScan>,
    collator: Option<CollatorBorrowed<'static>>,
    _sort_changed: Subscription,
    /// Cached visible-project indices, recomputed only when the key changes.
    visible_cache: RefCell<Option<CachedVisibleProjects>>,
    /// Bumped whenever the stored project list changes: by
    /// `Library::set_projects` and by `replace_project` for in-place edits.
    pub(super) projects_revision: u64,
    edits_revision: u64,
    /// Drop preview last painted for the active project drag, recorded
    /// during render so the `on_drag_move` throttle compares against what
    /// is actually on screen (an unrelated redraw can repaint mid-drag).
    /// Interior mutability: render paths only have `&self`.
    pub(super) project_drag_preview: RefCell<Option<ProjectDropPreview>>,
    /// Folder drag state last recorded during render, for the same
    /// `on_drag_move` throttling reason as `project_drag_preview`.
    pub(super) folder_drag_state: RefCell<Option<FolderDragState>>,
}

#[derive(PartialEq)]
struct VisibleCacheKey {
    projects_revision: u64,
    edits_revision: u64,
    sort: ProjectSort,
    query: String,
}

struct CachedVisibleProjects {
    key: VisibleCacheKey,
    indices: Rc<[usize]>,
}

struct EditScan {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for EditScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl ProjectCatalogView {
    pub(super) fn new(projects_dir: &Path, window: &mut Window, cx: &mut Context<Library>) -> Self {
        let path = refract_native::profile_path::Profile::from_projects_dir(projects_dir)
            .library_preferences_file();
        let preferences = LibraryPreferences::read(&path);
        let choices = [
            ProjectSort::Newest,
            ProjectSort::Oldest,
            ProjectSort::Name,
            ProjectSort::Edited,
        ]
        .into_iter()
        .map(SortChoice)
        .collect::<Vec<_>>();
        let sort = cx.new(|cx| {
            let mut state = SelectState::new(choices, None, window, cx);
            state.set_selected_value(&preferences.sort, window, cx);
            state
        });
        let sort_changed = cx.subscribe(&sort, |library, _, event, cx| {
            if let SelectEvent::Confirm(Some(choice)) = event
                && library.catalog.preferences.sort != *choice
            {
                library.catalog.preferences.sort = *choice;
                library.save_library_preferences(cx);
                library.refresh_project_edits(cx);
                cx.notify();
            }
        });
        let locale = sys_locale::get_locale()
            .and_then(|locale| locale.parse::<Locale>().ok())
            .unwrap_or(Locale::UNKNOWN);
        let collator = Collator::try_new((&locale).into(), Default::default())
            .or_else(|_| Collator::try_new(Default::default(), Default::default()))
            .ok();
        Self {
            folders: ProjectFolders::read(projects_dir),
            expanded_folders: Default::default(),
            folder_grab_y: px(0.),
            project_landing: None,
            project_lift: Weak::default(),
            project_drop_area: Default::default(),
            project_drop_slot: Default::default(),
            folder_landing: None,
            folder_lift: Default::default(),
            folder_headers: Default::default(),
            folder_bounds: Default::default(),
            folder_positions: Default::default(),
            folder_motion_scope: None,
            folder_slides: Default::default(),
            preferences,
            path,
            sort,
            edits: HashMap::new(),
            edit_scan: None,
            collator,
            _sort_changed: sort_changed,
            visible_cache: RefCell::default(),
            projects_revision: 0,
            edits_revision: 0,
            project_drag_preview: RefCell::default(),
            folder_drag_state: RefCell::default(),
        }
    }

    pub(super) fn is_grid(&self) -> bool {
        self.preferences.grid
    }

    pub(super) fn reload_preferences(
        &mut self,
        persistence: &super::async_persistence::AsyncPersistence,
        window: &mut Window,
        cx: &mut Context<Library>,
    ) {
        // A queued background write is newer than the file on disk;
        // reloading now would regress the preference it is about to save.
        if persistence.is_pending(&self.path) {
            return;
        }
        self.preferences = LibraryPreferences::read(&self.path);
        self.sort.update(cx, |state, cx| {
            state.set_selected_value(&self.preferences.sort, window, cx)
        });
    }

    /// Indices of the projects matching `query` in display order, backed by
    /// a cache that is invalidated only when the project list, query, sort,
    /// or edit times change — so repeat renders during scrolling, hover, and
    /// unrelated notifications do not re-filter or re-sort (ICU collation).
    pub(super) fn visible_project_indices(&self, projects: &[Project], query: &str) -> Rc<[usize]> {
        let key = VisibleCacheKey {
            projects_revision: self.projects_revision,
            edits_revision: self.edits_revision,
            sort: self.preferences.sort,
            query: query.to_owned(),
        };
        if let Some(cached) = self.visible_cache.borrow().as_ref()
            && cached.key == key
            && cached.indices.iter().all(|index| *index < projects.len())
        {
            return cached.indices.clone();
        }
        let indices: Rc<[usize]> = visible_indices(
            projects,
            query,
            self.preferences.sort,
            &self.edits,
            |a, b| {
                self.collator
                    .as_ref()
                    .map_or_else(|| a.cmp(b), |collator| collator.compare(a, b))
            },
        )
        .into();
        *self.visible_cache.borrow_mut() = Some(CachedVisibleProjects {
            key,
            indices: indices.clone(),
        });
        indices
    }

    fn set_edits(&mut self, edits: HashMap<String, SystemTime>) {
        self.edits = edits;
        self.edits_revision += 1;
    }

    /// Replace a stored project record in place (entry moves, project
    /// setting changes) and invalidate the visible-projects cache, so
    /// returning to the projects list never shows the old record. Returns
    /// whether a stored entry was replaced.
    pub(super) fn replace_project(&mut self, projects: &mut [Project], project: Project) -> bool {
        let Some(stored) = projects.iter_mut().find(|stored| stored.id == project.id) else {
            return false;
        };
        *stored = project;
        self.projects_revision += 1;
        true
    }

    pub(super) fn cancel_edit_scan(&mut self) {
        self.edit_scan = None;
    }

    pub(super) fn sort_control(&self, palette: Palette) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .text_size(px(12.))
            .line_height(px(18.))
            .child(div().text_color(rgb(palette.muted)).child("Sort"))
            .child(
                div()
                    .id("project-sort")
                    .relative()
                    .h(px(36.))
                    .rounded(px(6.))
                    .bg(rgb(palette.surface))
                    .hover(move |style| style.bg(rgb(palette.hover)))
                    .child(
                        // Size the control from the selected label plus its two borders,
                        // horizontal padding, and space for the dropdown indicator.
                        div()
                            .invisible()
                            .whitespace_nowrap()
                            .pl(px(11.))
                            .pr(px(27.))
                            .child(SortChoice(self.preferences.sort).title()),
                    )
                    .child(
                        div().absolute().inset_0().child(
                            Select::new(&self.sort)
                                .appearance(false)
                                .with_size(Size::Small)
                                .icon(Icon::empty().path("refract/chevron-down.svg"))
                                .h(px(36.))
                                .px(px(10.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(rgb(palette.text))
                                .border_color(rgb(palette.form_border)),
                        ),
                    ),
            )
    }
}

impl Library {
    /// Persist library sort/grid preferences off the UI thread. The
    /// in-memory preference is already updated by the caller; failures
    /// surface as a toast via `note_persistence_error`.
    pub(super) fn save_library_preferences(&mut self, cx: &mut Context<Self>) {
        let preferences = self.catalog.preferences;
        let path = self.catalog.path.clone();
        self.persistence.enqueue(
            cx,
            path.clone(),
            "Couldn’t save the project library preferences.",
            move || preferences.save(&path),
            |_, _| {},
            |library, cx, message| library.note_persistence_error(message, cx),
        );
    }

    pub(super) fn set_library_grid(&mut self, grid: bool, cx: &mut Context<Self>) {
        if self.catalog.preferences.grid != grid {
            self.catalog.preferences.grid = grid;
            self.save_library_preferences(cx);
            cx.notify();
        }
    }

    pub(super) fn refresh_project_edits(&mut self, cx: &mut Context<Self>) {
        self.catalog.cancel_edit_scan();
        if self.catalog.preferences.sort != ProjectSort::Edited || self.selection.is_some() {
            return;
        }
        let projects = match &self.projects {
            Some(Ok(projects)) if !projects.is_empty() => projects.clone(),
            _ => {
                self.catalog.set_edits(HashMap::new());
                return;
            }
        };
        let root = self.projects_dir.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let scan_cancel = cancel.clone();
        let scan = cx
            .background_executor()
            .spawn(async move { latest_edits(&root, &projects, &scan_cancel) });
        let guard = cancel.clone();
        let task = cx.spawn(async move |library, cx| {
            let dates = scan.await;
            if guard.load(Ordering::Relaxed) {
                return;
            }
            let _ = library.update(cx, |library, cx| {
                library.catalog.set_edits(dates);
                library.catalog.edit_scan = None;
                cx.notify();
            });
        });
        self.catalog.edit_scan = Some(EditScan {
            cancel,
            _task: task,
        });
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::TestAppContext;
    use gpui_component::Root;
    use refract_native::{create_project, list_projects, rename_project, trash_project};
    use std::time::Duration;

    #[gpui::test]
    fn visible_project_cache_invalidates_on_query_sort_list_and_edit_changes(
        cx: &mut TestAppContext,
    ) {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let alpha = create_project(&projects_dir, "Alpha").unwrap();
        create_project(&projects_dir, "Beta").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects_dir.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();

        macro_rules! visible {
            ($query:expr) => {{
                cx.update(|_, app| {
                    library.update(app, |view, _| {
                        let records = view.projects.as_ref().unwrap().as_ref().unwrap();
                        let indices = view.catalog.visible_project_indices(records, $query);
                        let names = indices
                            .iter()
                            .map(|index| records[*index].name.clone())
                            .collect::<Vec<_>>();
                        (indices, names)
                    })
                })
            }};
        }

        // Both projects are visible; a repeat call with unchanged inputs is
        // served from the cache (same allocation). Creation timestamps can
        // tie at millisecond resolution, so only the set is asserted here.
        let (indices, mut names) = visible!("");
        names.sort();
        assert_eq!(names, ["Alpha", "Beta"]);
        let (cached, mut cached_names) = visible!("");
        assert!(Rc::ptr_eq(&indices, &cached));
        cached_names.sort();
        assert_eq!(cached_names, names);

        // Query edits invalidate, then cache again.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.project_query.update(cx, |input, cx| {
                    input.set_value("ALP", window, cx);
                });
            });
        });
        let (filtered, names) = visible!("alp");
        assert_eq!(names, ["Alpha"]);
        assert!(!Rc::ptr_eq(&indices, &filtered));
        let (filtered_cached, _) = visible!("alp");
        assert!(Rc::ptr_eq(&filtered, &filtered_cached));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.project_query.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
            });
        });

        // Sort changes invalidate.
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.catalog.preferences.sort = ProjectSort::Name;
                cx.notify();
            });
        });
        let (sorted, names) = visible!("");
        assert_eq!(names, ["Alpha", "Beta"]);
        assert!(!Rc::ptr_eq(&indices, &sorted));

        // Renaming replaces the project list and invalidates; the renamed
        // project no longer matches its old lowercased name.
        rename_project(&projects_dir, &alpha, "Zeta").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.set_projects(list_projects(&projects_dir), window, cx);
            });
        });
        let (renamed, names) = visible!("");
        assert_eq!(names, ["Beta", "Zeta"]);
        assert!(!Rc::ptr_eq(&sorted, &renamed));
        let (_, names) = visible!("alp");
        assert!(names.is_empty());
        let (_, names) = visible!("zet");
        assert_eq!(names, ["Zeta"]);

        // Adding a project invalidates.
        let gamma = create_project(&projects_dir, "Gamma").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.set_projects(list_projects(&projects_dir), window, cx);
            });
        });
        let (added, names) = visible!("");
        assert_eq!(names, ["Beta", "Gamma", "Zeta"]);
        assert!(!Rc::ptr_eq(&renamed, &added));

        // Deleting a project invalidates.
        let beta = list_projects(&projects_dir)
            .unwrap()
            .into_iter()
            .find(|project| project.name == "Beta")
            .unwrap();
        trash_project(&projects_dir, &beta).unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.set_projects(list_projects(&projects_dir), window, cx);
            });
        });
        let (deleted, names) = visible!("");
        assert_eq!(names, ["Gamma", "Zeta"]);
        assert!(!Rc::ptr_eq(&added, &deleted));

        // Edit-time updates invalidate on their own: prime the cache in
        // Edited mode (Gamma most recent), then change only the edit times
        // (Zeta now most recent) with no sort or list change.
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                let mut edits = HashMap::new();
                edits.insert(
                    gamma.id.clone(),
                    SystemTime::UNIX_EPOCH + Duration::from_secs(200),
                );
                edits.insert(
                    alpha.id.clone(),
                    SystemTime::UNIX_EPOCH + Duration::from_secs(100),
                );
                view.catalog.preferences.sort = ProjectSort::Edited;
                view.catalog.set_edits(edits);
                cx.notify();
            });
        });
        let (primed, names) = visible!("");
        assert_eq!(names, ["Gamma", "Zeta"]);
        assert!(!Rc::ptr_eq(&deleted, &primed));
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                let mut edits = HashMap::new();
                edits.insert(
                    gamma.id.clone(),
                    SystemTime::UNIX_EPOCH + Duration::from_secs(100),
                );
                edits.insert(
                    alpha.id.clone(),
                    SystemTime::UNIX_EPOCH + Duration::from_secs(200),
                );
                view.catalog.set_edits(edits);
                cx.notify();
            });
        });
        let (edited, names) = visible!("");
        assert_eq!(names, ["Zeta", "Gamma"]);
        assert!(!Rc::ptr_eq(&primed, &edited));
        let (edited_cached, edited_names) = visible!("");
        assert!(Rc::ptr_eq(&edited, &edited_cached));
        assert_eq!(edited_names, ["Zeta", "Gamma"]);
    }
}
