use super::{
    Library, Palette,
    project_drag::{
        ProjectDrag, ProjectDropPreview, ProjectDropTarget, ProjectHover, ProjectLanding,
        ProjectLift,
    },
    project_management_view::project_menu_item,
    project_view_transition::{CardKey, MovingCard, ProjectCardMorph, TransitioningCard},
    sidebar_disclosure::rotating_chevron,
    vertically_lifted_card::{CardPosition, SlidingCard, VerticallyLiftedCard},
    workspace_motion::layout_progress,
};
use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, Bounds, Context, FontWeight, Hsla,
    MouseButton, Pixels, Role, SharedString, TestSupportExt as _, Window, canvas, div, prelude::*,
    px, rgb, svg,
};
use gpui_component::{
    Disableable, Icon, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::DialogEntrance,
    input::{Input, InputState},
    menu::{DropdownMenu, PopupMenuItem},
    select::{Select, SelectItem, SelectState},
};
use refract_native::{Project, ProjectFilePath, project_catalog::save_catalog};
use serde::{Deserialize, Serialize};
#[cfg(all(test, feature = "ui-tests"))]
use std::path::Path;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::Read as _,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Instant,
};

const MAX_PROJECT_FOLDERS_BYTES: u64 = 2 * 1024 * 1024;
const FOLDER_BORDER: f32 = 1.;
const FOLDER_BODY_INDENT: f32 = 16.;
const FOLDER_GRID_END_PADDING: f32 = 12.;

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
pub(super) struct ProjectFolders {
    pub(super) names: BTreeMap<String, String>,
    pub(super) members: BTreeMap<String, String>,
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    parents: BTreeMap<String, String>,
}

impl ProjectFolders {
    #[cfg(all(test, feature = "ui-tests"))]
    fn path(projects: &Path) -> PathBuf {
        // Default-layout test helper; production code passes the real
        // profile because a custom projects directory may live anywhere.
        refract_native::profile_path::Profile::from_projects_dir(projects).project_folders_file()
    }

    pub(super) fn path_for_profile(profile: &refract_native::profile_path::Profile) -> PathBuf {
        profile.project_folders_file()
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn read(projects: &Path) -> Self {
        Self::read_from_path(Self::path(projects))
    }

    pub(super) fn read_for_profile(profile: &refract_native::profile_path::Profile) -> Self {
        Self::read_from_path(Self::path_for_profile(profile))
    }

    fn read_from_path(path: PathBuf) -> Self {
        let mut folders: Self = File::open(path)
            .ok()
            .and_then(|file| {
                let mut bytes = Vec::new();
                file.take(MAX_PROJECT_FOLDERS_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .ok()
                    .filter(|_| (bytes.len() as u64) <= MAX_PROJECT_FOLDERS_BYTES)
                    .and_then(|_| serde_json::from_slice(&bytes).ok())
            })
            .unwrap_or_default();
        folders
            .members
            .retain(|_, folder| folders.names.contains_key(folder));
        folders.parents.retain(|child, parent| {
            folders.names.contains_key(child) && folders.names.contains_key(parent)
        });
        // Break cycles so every folder remains reachable from the library.
        for id in folders.names.keys().cloned().collect::<Vec<_>>() {
            let path = folders.folder_path(&id);
            let cycle_edge = path
                .first()
                .filter(|first| folders.parents.contains_key(**first));
            if let Some(first) = cycle_edge.map(|id| (*id).to_owned()) {
                folders.parents.remove(&first);
            }
        }
        folders
    }

    fn ordered_folders(&self) -> Vec<(&String, &String)> {
        let mut folders: Vec<_> = self.names.iter().collect();
        folders.sort_by_cached_key(|(id, name)| {
            (
                self.order
                    .iter()
                    .position(|ordered| ordered == *id)
                    .unwrap_or(usize::MAX),
                name.to_lowercase(),
            )
        });
        folders
    }

    fn folder_path(&self, id: &str) -> Vec<&str> {
        let mut path = Vec::new();
        let mut current = self.names.get_key_value(id).map(|(id, _)| id.as_str());
        while let Some(id) = current {
            if path.contains(&id) {
                break;
            }
            path.push(id);
            current = self.parents.get(id).map(String::as_str);
        }
        path.reverse();
        path
    }

    fn display_path(&self, id: &str) -> String {
        self.folder_path(id)
            .into_iter()
            .map(|id| self.names[id].as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }

    /// Ids of `visible` projects (in sort order) whose cards the home
    /// screen renders, in rendered order: expanded folder sections
    /// first (a folder's subfolder sections before its own cards,
    /// matching `project_folder_level`), then root cards. While
    /// searching, every visible project renders as a root card.
    /// Members of collapsed folders are omitted: they are not on
    /// screen, so callers that cap their work (the project thumbnail
    /// scan) must not let hidden projects crowd out rendered ones.
    pub(super) fn rendered_order(
        &self,
        visible: &[&Project],
        expanded: &HashSet<String>,
        searching: bool,
    ) -> Vec<String> {
        if searching {
            return visible.iter().map(|project| project.id.clone()).collect();
        }
        fn level(
            folders: &ProjectFolders,
            ordered: &[(&String, &String)],
            visible: &[&Project],
            expanded: &HashSet<String>,
            parent: Option<&str>,
            order: &mut Vec<String>,
        ) {
            for &(id, _) in ordered {
                if folders.parents.get(id).map(String::as_str) != parent || !expanded.contains(id) {
                    continue;
                }
                level(folders, ordered, visible, expanded, Some(id), order);
                order.extend(
                    visible
                        .iter()
                        .filter(|project| folders.members.get(&project.id) == Some(id))
                        .map(|project| project.id.clone()),
                );
            }
        }
        let mut order = Vec::new();
        let ordered = self.ordered_folders();
        level(self, &ordered, visible, expanded, None, &mut order);
        order.extend(
            visible
                .iter()
                .filter(|project| !self.members.contains_key(&project.id))
                .map(|project| project.id.clone()),
        );
        order
    }

    fn has_promotion_conflict(&self, folder: &str) -> bool {
        let parent = self.parents.get(folder);
        self.parents
            .iter()
            .filter(|(_, id)| id.as_str() == folder)
            .any(|(child, _)| {
                self.names.iter().any(|(id, name)| {
                    id != folder
                        && self.parents.get(id) == parent
                        && name.to_lowercase() == self.names[child].to_lowercase()
                })
            })
    }

    fn can_nest(&self, source: &str, target: &str) -> bool {
        self.names.contains_key(source)
            && self.names.contains_key(target)
            && !self.folder_path(target).contains(&source)
            && !self.names.iter().any(|(id, name)| {
                id != source
                    && self.parents.get(id).is_some_and(|parent| parent == target)
                    && name.to_lowercase() == self.names[source].to_lowercase()
            })
    }

    fn reorder(&mut self, source: &str, target: &str) {
        if self.parents.get(source) != self.parents.get(target) {
            return;
        }
        let mut order: Vec<_> = self
            .ordered_folders()
            .into_iter()
            .map(|(id, _)| id.clone())
            .collect();
        let Some(from) = order.iter().position(|id| id == source) else {
            return;
        };
        let Some(to) = order.iter().position(|id| id == target) else {
            return;
        };
        let moved = order.remove(from);
        order.insert(to, moved);
        self.order = order;
    }
}

pub(super) struct ProjectFolderSlide {
    start: Instant,
    from: f32,
    expanded: bool,
    preview: bool,
    extent: Rc<Cell<Option<Pixels>>>,
    frame_time: Instant,
    paused_at: Option<Instant>,
}

impl ProjectFolderSlide {
    fn openness(&self, now: Instant) -> Option<f32> {
        let progress = layout_progress(self.start, self.paused_at.unwrap_or(now))?;
        let to = if self.expanded { 1. } else { 0. };
        Some(self.from + (to - self.from) * progress)
    }

    pub(super) fn hold(&mut self) {
        self.paused_at.get_or_insert(self.frame_time);
    }

    pub(super) fn resume(&mut self, cx: &App) -> bool {
        let Some(paused_at) = self.paused_at.take() else {
            return false;
        };
        self.start += cx
            .background_executor()
            .now()
            .saturating_duration_since(paused_at);
        true
    }
}

#[derive(Clone)]
pub(super) struct FolderDrag(String);

struct FolderDragView {
    _lift: Option<Rc<FolderLift>>,
}

impl gpui::Render for FolderDragView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

pub(super) struct FolderLanding {
    pub(super) start: Instant,
    id: String,
    from: Bounds<Pixels>,
    width_delta: Pixels,
}

pub(super) struct FolderLift {
    id: String,
    grab_y: Pixels,
    scroll_y: Pixels,
    bounds: BTreeMap<String, Bounds<Pixels>>,
    headers: BTreeMap<String, Bounds<Pixels>>,
    target: RefCell<Option<String>>,
    gap_bounds: Cell<Option<Bounds<Pixels>>>,
    gap_position: Rc<Cell<Option<CardPosition>>>,
    root_slot_bounds: Cell<Option<Bounds<Pixels>>>,
}

impl FolderLift {
    fn nesting_target<'a>(
        &'a self,
        window: &Window,
        scroll: &gpui::ScrollHandle,
        folders: &ProjectFolders,
        expanded: &HashSet<String>,
        headers: &'a BTreeMap<String, Bounds<Pixels>>,
        cards: &BTreeMap<String, Bounds<Pixels>>,
    ) -> Option<&'a str> {
        let pointer = window.mouse_position();
        if !scroll.bounds().contains(&pointer) {
            return None;
        }
        let over_gap = self
            .gap_bounds
            .get()
            .is_some_and(|gap| gap.contains(&pointer));
        let original = pointer - gpui::point(px(0.), scroll.offset().y - self.scroll_y);
        let reorder_target = self.target.borrow();
        headers
            .iter()
            .filter_map(|(id, header)| {
                let path = folders.folder_path(id);
                if path.contains(&self.id.as_str())
                    || path
                        .iter()
                        .take(path.len().saturating_sub(1))
                        .any(|ancestor| {
                            !expanded.contains(*ancestor)
                                || !cards
                                    .get(*ancestor)
                                    .is_some_and(|bounds| bounds.contains(&pointer))
                        })
                {
                    return None;
                }
                let hit_header = if over_gap {
                    reorder_target.as_ref() == Some(id)
                        && self
                            .headers
                            .get(id)
                            .is_some_and(|header| header.contains(&original))
                } else {
                    header.contains(&pointer)
                };
                let hit_body = cards.get(id).is_some_and(|bounds| {
                    pointer.y >= header.bottom() + px(7.) && bounds.contains(&pointer)
                });
                (hit_header || hit_body).then_some((path.len(), id.as_str()))
            })
            .max_by_key(|(depth, _)| *depth)
            .filter(|(_, id)| expanded.contains(*id))
            .map(|(_, id)| id)
    }

    fn over_library(&self, window: &Window, scroll: &gpui::ScrollHandle) -> bool {
        let pointer = window.mouse_position();
        let original = pointer - gpui::point(px(0.), scroll.offset().y - self.scroll_y);
        scroll.bounds().contains(&pointer)
            && !self
                .bounds
                .values()
                .any(|bounds| bounds.contains(&original))
    }

    fn can_land_at_root(
        &self,
        window: &Window,
        scroll: &gpui::ScrollHandle,
        folders: &ProjectFolders,
    ) -> bool {
        folders.parents.contains_key(&self.id)
            && (self.root_slot_bounds.get().is_some_and(|slot| {
                let pointer = window.mouse_position();
                scroll.bounds().contains(&pointer) && slot.contains(&pointer)
            }) || (self.over_library(window, scroll)
                && self.landing(window, scroll, &folders.parents).is_none()))
            && !folders.names.iter().any(|(id, name)| {
                !folders.parents.contains_key(id)
                    && name.to_lowercase() == folders.names[&self.id].to_lowercase()
            })
    }

    fn landing(
        &self,
        window: &Window,
        scroll: &gpui::ScrollHandle,
        parents: &BTreeMap<String, String>,
    ) -> Option<String> {
        let pointer = window.mouse_position();
        if !scroll.bounds().contains(&pointer) {
            return None;
        }
        if self
            .gap_bounds
            .get()
            .is_some_and(|gap| gap.contains(&pointer))
        {
            return self.target.borrow().clone();
        }
        let original_pointer = pointer - gpui::point(px(0.), scroll.offset().y - self.scroll_y);
        self.bounds.iter().find_map(|(id, bounds)| {
            (id != &self.id
                && parents.get(id) == parents.get(&self.id)
                && bounds.contains(&original_pointer))
            .then(|| id.clone())
        })
    }
}

/// Shared inputs for the root list and every level of expanded folders.
#[derive(Clone, Copy)]
pub(super) struct ProjectRows<'a> {
    pub(super) projects: &'a [&'a Project],
    pub(super) query: &'a str,
    pub(super) show_date: bool,
    pub(super) columns: u16,
    pub(super) palette: Palette,
    pub(super) preview: Option<&'a ProjectDropPreview>,
    pub(super) drag: Option<&'a FolderDragState>,
}

/// The visual state of an active folder drag that a re-render can change:
/// the lifted card's vertical position, the reorder gap target, the nesting
/// highlight, and the root drop slot. `on_drag_move` only notifies when this
/// actually changes, instead of rebuilding the home screen on every move.
#[derive(Clone, PartialEq)]
pub(super) struct FolderDragState {
    lift_top: Pixels,
    scroll_y: Pixels,
    reorder_target: Option<String>,
    nesting_target: Option<String>,
    root_drop: bool,
}

#[derive(Clone)]
struct FolderChoice(String, Option<String>);

impl SelectItem for FolderChoice {
    type Value = Option<String>;

    fn title(&self) -> SharedString {
        self.0.clone().into()
    }

    fn value(&self) -> &Self::Value {
        &self.1
    }
}

fn button(label: &'static str, palette: Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .role(gpui::Role::Button)
        .aria_label(label)
        .tab_index(0)
        .rounded_md()
        .px_3()
        .py_2()
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(palette.selection)))
        .focus(move |style| style.bg(rgb(palette.selection)))
}

impl Library {
    // Preview, drag notifications and release must agree on the destination.
    fn folder_drop_target(
        &self,
        lift: &FolderLift,
        window: &Window,
        cx: &App,
    ) -> (bool, Option<String>) {
        if !self.project_query.read(cx).value().is_empty() {
            return (false, None);
        }
        let folders = &self.catalog.folders;
        if lift.can_land_at_root(window, &self.project_scroll, folders) {
            return (true, None);
        }
        let parent = folders.parents.get(&lift.id);
        let target = lift
            .nesting_target(
                window,
                &self.project_scroll,
                folders,
                &self.catalog.expanded_folders,
                &self.catalog.folder_headers.borrow(),
                &self.catalog.folder_bounds.borrow(),
            )
            .filter(|target| parent.is_none_or(|parent| parent != target))
            .map(str::to_owned);
        (false, target)
    }

    pub(super) fn finish_folder_drag(
        &mut self,
        drag: &FolderDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lift) = self
            .catalog
            .folder_lift
            .upgrade()
            .filter(|lift| lift.id == drag.0)
        else {
            return;
        };
        let (root_drop, nesting_target) = self.folder_drop_target(&lift, window, cx);
        let mut landing_width = None;
        let mut moved_scope = None;
        if root_drop {
            if self.update_project_folders(window, cx, |folders| {
                folders.parents.remove(&drag.0);
            }) {
                landing_width = lift.root_slot_bounds.get().map(|slot| slot.size.width);
                moved_scope = Some(None);
            }
        } else if let Some(target) = nesting_target.as_deref() {
            if self.catalog.folders.can_nest(&drag.0, target)
                && self.update_project_folders(window, cx, |folders| {
                    folders.parents.insert(drag.0.clone(), target.to_owned());
                })
            {
                self.reveal_project_folder(target, window, cx);
                landing_width = lift.bounds.get(target).map(|bounds| {
                    let grid_padding = if self.catalog.is_grid() {
                        FOLDER_GRID_END_PADDING
                    } else {
                        0.
                    };
                    let body_inset = px(FOLDER_BODY_INDENT + grid_padding + 2. * FOLDER_BORDER);
                    bounds.size.width - body_inset
                });
                moved_scope = Some(nesting_target);
            }
        } else if let Some(target) =
            lift.landing(window, &self.project_scroll, &self.catalog.folders.parents)
        {
            self.update_project_folders(window, cx, |folders| folders.reorder(&drag.0, &target));
        }
        let top = window.mouse_position().y - lift.grab_y - self.project_scroll.offset().y;
        self.catalog
            .folder_positions
            .borrow_mut()
            .entry(drag.0.clone())
            .or_default()
            .set(Some(CardPosition {
                target: top,
                from: top,
                start: cx.background_executor().now(),
            }));
        if let Some(scope) = moved_scope {
            let scroll = self.project_scroll.offset();
            if !cx.reduce_motion()
                && let Some(target_width) = landing_width
                && let Some(mut from) = lift.bounds.get(&drag.0).copied()
            {
                let width_delta = from.size.width - target_width;
                from.origin.x -= scroll.x;
                from.origin.y = top;
                self.catalog.folder_landing = Some(FolderLanding {
                    start: cx.background_executor().now(),
                    id: drag.0.clone(),
                    from,
                    width_delta,
                });
                self.schedule_landing_expiry(window, cx);
            }
            self.catalog.folder_motion_scope = Some(scope);
        }
        cx.notify();
    }

    pub(super) fn update_project_folders(
        &mut self,
        _window: &Window,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut ProjectFolders),
    ) -> bool {
        let mut folders = self.catalog.folders.clone();
        edit(&mut folders);
        // Apply immediately and persist on the background writer, which
        // keeps `fsync` (critical user data) off the UI thread. Writes
        // for this path serialize latest-write-wins, so rapid folder
        // edits never land out of order; failures surface as a toast.
        self.catalog.folders = folders.clone();
        let path = ProjectFolders::path_for_profile(&self.profile);
        let attempted = Arc::new(folders.clone());
        self.persistence.enqueue_critical(
            cx,
            path.clone(),
            "Could not save project folders.",
            move || save_catalog(&path, &folders),
            {
                // Only a successful write advances the persisted snapshot.
                let attempted = attempted.clone();
                move |library, _cx| {
                    library.last_persisted_project_folders = (*attempted).clone();
                }
            },
            {
                let attempted = attempted.clone();
                move |library, cx, message| {
                    // The reporter only runs for the latest write, so
                    // restore the last-persisted snapshot (not this
                    // edit's optimistic predecessor, which may itself
                    // never have reached disk) when nothing newer has
                    // replaced it in memory; a retry of the same move
                    // then re-attempts the save instead of
                    // short-circuiting on the optimistic state.
                    if library.catalog.folders == *attempted {
                        library.catalog.folders = library.last_persisted_project_folders.clone();
                    }
                    library.note_persistence_error(message, cx);
                }
            },
        );
        cx.notify();
        true
    }

    pub(super) fn new_project_folder_button(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        button("New folder", palette)
            .test_support()
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new("New folder").build(window, cx)
            })
            .child(
                svg()
                    .path("refract/folder-plus.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.muted)),
            )
            .on_click(cx.listener(|library, _, window, cx| {
                library.edit_project_folder(None, None, window, cx)
            }))
    }

    fn edit_project_folder(
        &mut self,
        folder: Option<String>,
        parent: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let name = folder
            .as_ref()
            .and_then(|id| self.catalog.folders.names.get(id))
            .cloned()
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        let field = input.clone();
        let library = cx.weak_entity();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let input = field.clone();
            let folder = folder.clone();
            let parent = parent.clone();
            dialog
                .when(folder.is_none() && parent.is_none(), |dialog| {
                    dialog.entrance(DialogEntrance::Fade)
                })
                .title(crate::dialog_title(if folder.is_some() {
                    "Rename folder"
                } else if parent.is_some() {
                    "New subfolder"
                } else {
                    "New folder"
                }))
                .close_button(false)
                .footer(crate::dialog_form_footer(
                    &confirm_focus,
                    if folder.is_some() { "Rename" } else { "Create" },
                ))
                .child("Folder name")
                .child(Input::new(&field))
                .on_ok(move |_, window, app| {
                    let name = input.read(app).value().trim().to_owned();
                    let id = folder
                        .clone()
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    submit
                        .update(app, |library, cx| {
                            let folders = &library.catalog.folders;
                            let parent = folder
                                .as_ref()
                                .and_then(|id| folders.parents.get(id))
                                .or(parent.as_ref());
                            let message =
                                if parent.is_some_and(|id| !folders.names.contains_key(id)) {
                                    Some("The parent folder no longer exists.")
                                } else if name.is_empty() {
                                    Some("Enter a folder name.")
                                } else if ProjectFilePath::validate_component(&name).is_err() {
                                    Some("Enter a valid folder name.")
                                } else if library.catalog.folders.names.iter().any(
                                    |(other_id, other_name)| {
                                        *other_id != id
                                            && folders.parents.get(other_id) == parent
                                            && other_name.to_lowercase() == name.to_lowercase()
                                    },
                                ) {
                                    Some("A folder with that name already exists.")
                                } else {
                                    None
                                };
                            if let Some(message) = message {
                                library.show_toast(message, true, window, cx);
                                return false;
                            }
                            let parent = parent.cloned();
                            let saved = library.update_project_folders(window, cx, |folders| {
                                if let Some(parent) = &parent {
                                    folders.parents.insert(id.clone(), parent.clone());
                                }
                                folders.names.insert(id, name);
                            });
                            if saved
                                && folder.is_none()
                                && let Some(parent) = parent
                            {
                                library.reveal_project_folder(&parent, window, cx);
                            }
                            saved
                        })
                        .unwrap_or(true)
                })
        });
        window.defer(cx, move |window, app| {
            input.update(app, |state, cx| state.focus(window, cx))
        });
    }

    pub(super) fn move_project_folder_button(
        &self,
        project: &Project,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let id = project.id.clone();
        (!self.catalog.folders.names.is_empty()).then(|| {
            project_menu_item(
                "Move to folder",
                "refract/folder.svg",
                palette,
                true,
                cx,
                move |library, window, cx| {
                    library.dismiss_project_menu(cx);
                    library.choose_project_folder(&id, window, cx);
                },
            )
        })
    }

    pub(super) fn move_project_out_of_folder_button(
        &self,
        project: &Project,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let id = project.id.clone();
        self.catalog.folders.members.contains_key(&id).then(|| {
            project_menu_item(
                "Move out of folder",
                "refract/folder.svg",
                palette,
                true,
                cx,
                move |library, window, cx| {
                    library.dismiss_project_menu(cx);
                    library.move_project_to_folder(&id, None, window, cx);
                },
            )
        })
    }

    fn choose_project_folder(
        &mut self,
        project: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let mut choices: Vec<_> = self
            .catalog
            .folders
            .names
            .keys()
            .map(|id| {
                let path = self.catalog.folders.display_path(id);
                FolderChoice(format!("In {path}"), Some(id.clone()))
            })
            .collect();
        choices.sort_by_cached_key(|choice| choice.0.to_lowercase());
        choices.insert(0, FolderChoice("Your projects".into(), None));
        let current = self.catalog.folders.members.get(project).cloned();
        let select = cx.new(|cx| {
            let mut state = SelectState::new(choices, None, window, cx);
            state.set_selected_value(&current, window, cx);
            state
        });
        let project = project.to_owned();
        let library = cx.weak_entity();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let project = project.clone();
            let destination = select.clone();
            dialog
                .title(crate::dialog_title("Move to folder"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, "Move"))
                .child(Select::new(&select).cursor_pointer())
                .on_ok(move |_, window, app| {
                    let Some(folder) = destination.read(app).selected_value().cloned() else {
                        return false;
                    };
                    submit
                        .update(app, |library, cx| {
                            library.move_project_to_folder(&project, folder, window, cx)
                        })
                        .unwrap_or(true)
                })
        });
    }

    fn move_project_to_folder(
        &mut self,
        project: &str,
        folder: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if folder
            .as_ref()
            .is_some_and(|id| !self.catalog.folders.names.contains_key(id))
        {
            self.show_toast("The destination folder no longer exists.", true, window, cx);
            return false;
        }
        if self.catalog.folders.members.get(project) == folder.as_ref() {
            if let Some(folder) = folder {
                self.reveal_project_folder(&folder, window, cx);
                cx.notify();
            }
            return true;
        }
        let saved = self.update_project_folders(window, cx, |folders| {
            if let Some(id) = &folder {
                folders.members.insert(project.to_owned(), id.clone());
            } else {
                folders.members.remove(project);
            }
        });
        if saved && let Some(folder) = folder {
            self.reveal_project_folder(&folder, window, cx);
        }
        saved
    }

    fn project_drop_target(
        &self,
        lift: &ProjectLift,
        query: &str,
        window: &Window,
    ) -> Option<ProjectDropTarget> {
        let pointer = window.mouse_position();
        let scroll = self.project_scroll.offset();
        let mut hover = lift.hover.borrow_mut();
        let previous = hover.as_ref().filter(|previous| previous.scroll == scroll);
        let area = self.catalog.project_drop_area.get();
        let folders = self.catalog.folder_bounds.borrow();
        let visible = |path: &[&str]| {
            !query.is_empty()
                || path
                    .iter()
                    .take(path.len().saturating_sub(1))
                    .all(|ancestor| {
                        self.catalog.expanded_folders.contains(*ancestor)
                            && folders
                                .get(*ancestor)
                                .is_some_and(|bounds| bounds.contains(&pointer))
                    })
        };
        let target = if pointer.x < area.left()
            || pointer.x >= area.right()
            || pointer.y < area.top().max(px(super::WORKSPACE_HEADER_HEIGHT))
            || pointer.y >= window.viewport_size().height
        {
            None
        } else if let Some(previous) = previous
            && match &previous.target {
                Some(ProjectDropTarget::Folder(folder)) => {
                    visible(&self.catalog.folders.folder_path(folder))
                }
                _ => true,
            }
            && (pointer == previous.pointer
                || (self.catalog.project_drop_slot.get().is_some_and(|slot| {
                    (pointer - previous.entry).magnitude() <= 12. || slot.contains(&pointer)
                })))
        {
            // Keep the target through small pointer movements when the source shrinks
            // and moves the destination away from the original hit.
            previous.target.clone()
        } else {
            Some(
                folders
                    .iter()
                    .filter_map(|(id, bounds)| {
                        if !bounds.contains(&pointer) {
                            return None;
                        }
                        let path = self.catalog.folders.folder_path(id);
                        visible(&path).then_some((path.len(), id))
                    })
                    .max_by_key(|(depth, _)| *depth)
                    .map_or(ProjectDropTarget::Library, |(_, id)| {
                        ProjectDropTarget::Folder(id.clone())
                    }),
            )
        };

        let entry = previous
            .filter(|previous| previous.target == target)
            .map_or(pointer, |previous| previous.entry);
        if hover.as_ref().and_then(|previous| previous.target.as_ref()) != target.as_ref() {
            self.catalog.project_drop_slot.set(None);
        }
        *hover = Some(ProjectHover {
            pointer,
            scroll,
            entry,
            target: target.clone(),
        });
        target
    }

    fn project_target_changes_membership(&self, id: &str, target: &ProjectDropTarget) -> bool {
        let current = self.catalog.folders.members.get(id);
        match target {
            ProjectDropTarget::Library => current.is_some(),
            ProjectDropTarget::Folder(folder) => current != Some(folder),
        }
    }

    pub(super) fn project_drop_preview(
        &self,
        query: &str,
        window: &Window,
        cx: &App,
    ) -> Option<ProjectDropPreview> {
        if let Some(landing) = &self.catalog.project_landing {
            return Some(landing.preview.clone());
        }
        let lift = self
            .catalog
            .project_lift
            .upgrade()
            .filter(|_| cx.has_active_drag())?;
        let target = self.project_drop_target(&lift, query, window)?;
        self.project_target_changes_membership(&lift.id, &target)
            .then(|| ProjectDropPreview {
                id: lift.id.clone(),
                target,
            })
    }

    /// The folder-drag visual state a re-render would paint right now,
    /// computed from the same lift inputs as `project_folder_rows` so the
    /// drag-move handler can skip notifications that change nothing.
    pub(super) fn folder_drag_state(&self, window: &Window, cx: &App) -> Option<FolderDragState> {
        let lift = self
            .catalog
            .folder_lift
            .upgrade()
            .filter(|_| cx.has_active_drag())?;
        let (root_drop, nesting_target) = self.folder_drop_target(&lift, window, cx);
        let reorder_target = if root_drop {
            None
        } else if nesting_target.is_some() {
            lift.target.borrow().clone()
        } else {
            lift.landing(window, &self.project_scroll, &self.catalog.folders.parents)
        };
        Some(FolderDragState {
            lift_top: window.mouse_position().y - lift.grab_y,
            scroll_y: self.project_scroll.offset().y,
            reorder_target,
            nesting_target,
            root_drop,
        })
    }

    pub(super) fn finish_project_drag(
        &mut self,
        drag: &ProjectDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lift) = self
            .catalog
            .project_lift
            .upgrade()
            .filter(|lift| lift.id == drag.id)
        else {
            return;
        };
        let query = self.project_query.read(cx).value().to_lowercase();
        let Some(target) = self.project_drop_target(&lift, &query, window) else {
            return;
        };
        let changed = self.project_target_changes_membership(&drag.id, &target);
        let folder = match &target {
            ProjectDropTarget::Folder(folder) => Some(folder.clone()),
            ProjectDropTarget::Library if changed => None,
            ProjectDropTarget::Library => return,
        };
        if self.move_project_to_folder(&drag.id, folder, window, cx)
            && changed
            && !cx.reduce_motion()
        {
            self.catalog.project_landing =
                ProjectLanding::new(drag, window, target, cx.background_executor().now());
            self.schedule_landing_expiry(window, cx);
        }
    }

    pub(super) fn project_scope_rows(
        &self,
        rows: ProjectRows<'_>,
        folder: Option<&str>,
        expanded: Option<bool>,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let ProjectRows {
            projects,
            query,
            preview,
            show_date,
            palette,
            ..
        } = rows;
        let searching = !query.is_empty();
        let grid = self.catalog.is_grid();
        let destination = preview.is_some_and(|preview| match &preview.target {
            ProjectDropTarget::Library => folder.is_none(),
            ProjectDropTarget::Folder(target) => folder == Some(target.as_str()),
        });
        projects
            .iter()
            .filter_map(|project| {
                if preview.is_some_and(|preview| preview.id == project.id) {
                    return destination.then(|| {
                        let slot = self.catalog.project_drop_slot.clone();
                        let landing = self.catalog.project_landing.clone();
                        let now = cx.background_executor().now();
                        let reveal = landing.as_ref().map_or(0., |landing| landing.reveal(now));
                        div()
                            .debug_selector(|| "project-drop-slot".into())
                            .relative()
                            .min_h(super::project_tile_height(grid))
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(rgb(palette.accent).opacity(0.55))
                                    .bg(rgb(palette.accent).opacity(0.09))
                                    .opacity(1. - reveal),
                            )
                            .child(div().opacity(reveal).child(self.project_row(
                                project,
                                show_date,
                                Some(false),
                                palette,
                                cx,
                            )))
                            .child(
                                canvas(
                                    move |bounds, window, cx| {
                                        slot.set(Some(bounds));
                                        if let Some(landing) = &landing {
                                            let mut card = landing.render(window, now, bounds);
                                            card.layout_as_root(
                                                window.viewport_size().map(Into::into),
                                                window,
                                                cx,
                                            );
                                            window.defer_draw(
                                                card,
                                                gpui::Point::default(),
                                                1,
                                                None,
                                            );
                                        }
                                    },
                                    |_, (), _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .into_any_element()
                    });
                }
                let member = self
                    .catalog
                    .folders
                    .members
                    .get(&project.id)
                    .map(String::as_str);
                (if searching {
                    folder.is_none()
                } else {
                    member == folder
                })
                .then(|| self.project_row(project, show_date, expanded, palette, cx))
            })
            .collect()
    }

    fn reveal_project_folder(&mut self, id: &str, window: &Window, cx: &App) {
        let mut first_opened = None;
        for folder in self.catalog.folders.folder_path(id) {
            if self.catalog.expanded_folders.insert(folder.to_owned()) {
                first_opened.get_or_insert_with(|| folder.to_owned());
            }
        }
        if let Some(folder) = first_opened
            && self.project_query.read(cx).value().is_empty()
        {
            self.start_project_folder_slide(&folder, true, window, cx);
        }
    }

    fn start_project_folder_slide(
        &mut self,
        folder: &str,
        expanded: bool,
        window: &Window,
        cx: &App,
    ) {
        // The disclosure changes row positions through layout on every frame.
        self.catalog.folder_motion_scope = None;
        let active = self.catalog.folder_slides.get_mut();
        if cx.reduce_motion() || !window.is_visible() {
            active.clear();
            return;
        }
        if expanded
            && let Some(slide) = active.get_mut(folder)
            && slide.preview
        {
            slide.preview = false;
            return;
        }
        let previous = active.remove(folder);
        let start = cx.background_executor().now();
        let from = previous
            .as_ref()
            .and_then(|slide| slide.openness(start))
            .unwrap_or(if expanded { 0. } else { 1. });
        active.insert(
            folder.to_owned(),
            ProjectFolderSlide {
                start,
                from,
                expanded,
                preview: false,
                extent: previous.map_or_else(Rc::default, |slide| slide.extent),
                frame_time: start,
                paused_at: None,
            },
        );
    }

    pub(super) fn project_folder_rows(
        &self,
        rows: ProjectRows<'_>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let ProjectRows {
            projects,
            query,
            preview: project_preview,
            ..
        } = rows;
        let mut slides = self.catalog.folder_slides.borrow_mut();
        let now = cx.background_executor().now();
        let preview_folder = match project_preview.map(|preview| &preview.target) {
            Some(ProjectDropTarget::Folder(folder))
                if !self.catalog.expanded_folders.contains(folder) =>
            {
                Some(folder)
            }
            _ => None,
        };
        if let Some(folder) = preview_folder
            && query.is_empty()
            && !cx.reduce_motion()
            && window.is_visible()
            && slides.get(folder).is_none_or(|slide| !slide.expanded)
        {
            let previous = slides.remove(folder);
            let from = previous
                .as_ref()
                .and_then(|slide| slide.openness(now))
                .unwrap_or(0.);
            slides.insert(
                folder.clone(),
                ProjectFolderSlide {
                    start: now,
                    from,
                    expanded: true,
                    preview: true,
                    extent: previous.map_or_else(Rc::default, |slide| slide.extent),
                    frame_time: now,
                    paused_at: None,
                },
            );
        }
        slides.retain(|folder, slide| {
            if !query.is_empty()
                || !self.catalog.folders.names.contains_key(folder)
                || cx.reduce_motion()
                || !window.is_visible()
            {
                return false;
            }
            if slide.preview {
                if preview_folder == Some(folder) {
                    slide.frame_time = now;
                    return true;
                }
                slide.from = slide.openness(now).unwrap_or(1.);
                slide.start = now;
                slide.expanded = false;
                slide.preview = false;
                slide.paused_at = None;
            }
            if slide.openness(now).is_none() {
                return false;
            }
            // Tab is handled by GPUI's root action before raw key listeners run.
            let keyboard_focus_in_body = slide.expanded
                && window.last_input_was_keyboard()
                && projects.iter().any(|project| {
                    self.catalog
                        .folders
                        .members
                        .get(&project.id)
                        .is_some_and(|id| {
                            self.catalog
                                .folders
                                .folder_path(id)
                                .contains(&folder.as_str())
                        })
                        && self.project_focus[&project.id]
                            .open
                            .contains_focused(window, cx)
                });
            slide.frame_time = now;
            !keyboard_focus_in_body
        });
        if slides
            .values()
            .any(|slide| slide.paused_at.is_none() && slide.openness(now).is_some())
        {
            window.request_animation_frame();
        }
        self.catalog.folder_bounds.borrow_mut().clear();
        self.catalog.folder_headers.borrow_mut().clear();
        let folders = self.catalog.folders.ordered_folders();
        self.project_folder_level(None, &folders, rows, &slides, window, cx)
    }

    fn project_folder_level(
        &self,
        parent: Option<&str>,
        folders: &[(&String, &String)],
        rows: ProjectRows<'_>,
        slides: &HashMap<String, ProjectFolderSlide>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let ProjectRows {
            query,
            columns,
            palette,
            preview: project_preview,
            drag,
            ..
        } = rows;
        let root_drop = drag.is_some_and(|state| state.root_drop);
        let nesting_target = drag.and_then(|state| state.nesting_target.as_deref());
        let lift = self.catalog.folder_lift.upgrade();
        let lift = lift.as_ref().filter(|_| cx.has_active_drag());
        let source_index = lift.and_then(|lift| folders.iter().position(|(id, _)| **id == lift.id));
        let parents = &self.catalog.folders.parents;
        let grid = self.catalog.is_grid();
        let root_slot = lift.filter(|_| parent.is_none() && root_drop);
        if parent.is_none()
            && let Some(lift) = lift
        {
            lift.root_slot_bounds.set(None);
        }
        let border = Hsla::from(rgb(palette.muted)).opacity(0.32);
        let mut visible: Vec<_> = folders
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, (id, name))| {
                if query.is_empty() {
                    parents.get(*id).map(String::as_str) == parent
                        || root_slot.is_some_and(|lift| lift.id == **id)
                } else {
                    name.to_lowercase().contains(query)
                }
            })
            .collect();
        let animate = window.is_visible()
            && !cx.reduce_motion()
            && self
                .catalog
                .folder_motion_scope
                .as_ref()
                .is_some_and(|scope| {
                    !query.is_empty()
                        || scope.as_deref() == parent
                        || (parent.is_none() && lift.is_some())
                });
        let mut show_gap = false;
        if let Some(lift) = lift
            && let Some(source) = source_index
            && let Some(from) = visible.iter().position(|(index, _)| *index == source)
        {
            let target = drag.and_then(|state| state.reorder_target.clone());
            let to = visible
                .iter()
                .position(|(_, (id, _))| Some(*id) == target.as_ref());
            lift.target.replace(target);
            lift.gap_bounds.set(None);
            if let Some(to) = to {
                let row = visible.remove(from);
                visible.insert(to, row);
                show_gap = true;
            }
        }
        visible
            .into_iter()
            .map(|(_, (id, name))| {
                if let Some(lift) = root_slot.filter(|lift| lift.id == *id)
                    && let Some(source) = lift.bounds.get(id)
                {
                    let lift = Rc::clone(lift);
                    return div()
                        .debug_selector(|| "project-folder-root-drop-slot".into())
                        .relative()
                        .when(grid, |slot| slot.col_span_full())
                        .when(!grid, |slot| slot.my(px(8.)))
                        .h(source.size.height)
                        .child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_lg()
                                .border_1()
                                .border_color(rgb(palette.accent).opacity(0.7))
                                .bg(rgb(palette.accent).opacity(0.09))
                                .text_sm()
                                .child("Move to library"),
                        )
                        .child(
                            canvas(
                                move |bounds, _, _| lift.root_slot_bounds.set(Some(bounds)),
                                |_, (), _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .into_any_element();
                }
                let name = if query.is_empty() {
                    name.clone()
                } else {
                    self.catalog.folders.display_path(id)
                };
                let root_lift_width = lift
                    .filter(|lift| root_drop && lift.id == *id)
                    .and_then(|lift| lift.bounds.get(id))
                    .map(|bounds| bounds.size.width);
                let live = parent.is_none()
                    || self
                        .catalog
                        .folders
                        .folder_path(id)
                        .into_iter()
                        .take_while(|ancestor| *ancestor != id)
                        .all(|ancestor| self.catalog.expanded_folders.contains(ancestor));
                let expanded = query.is_empty() && self.catalog.expanded_folders.contains(id);
                let frame = slides.get(id).and_then(|slide| {
                    slide
                        .openness(slide.frame_time)
                        .map(|openness| (slide, openness))
                });
                let project_hovered = project_preview.is_some_and(|preview| {
                    matches!(&preview.target, ProjectDropTarget::Folder(folder) if folder == id)
                });
                let body_visible = expanded || frame.is_some() || project_hovered;
                let openness = frame.map_or(
                    if expanded || project_hovered { 1. } else { 0. },
                    |(_, value)| value,
                );
                let toggle = id.clone();
                let bounds = Rc::new(Cell::new(Bounds::default()));
                let card_bounds = bounds.clone();
                let measured = self.catalog.folder_bounds.clone();
                let measured_id = id.clone();
                let position = self
                    .catalog
                    .folder_positions
                    .borrow_mut()
                    .entry(id.clone())
                    .or_default()
                    .clone();
                let headers = self.catalog.folder_headers.clone();
                let header_id = id.clone();
                let highlighted = nesting_target == Some(id.as_str())
                    && lift.is_some_and(|lift| self.catalog.folders.can_nest(&lift.id, id));
                let key = CardKey::Folder(id.clone());
                let landing = self
                    .catalog
                    .folder_landing
                    .as_ref()
                    .filter(|landing| landing.id == *id && !cx.reduce_motion())
                    .and_then(|landing| {
                        let progress =
                            layout_progress(landing.start, cx.background_executor().now())?;
                        window.request_animation_frame();
                        Some((
                            ProjectCardMorph {
                                horizontal: progress,
                                vertical: progress,
                            },
                            landing.from,
                            if query.is_empty() {
                                landing.width_delta * (1. - progress)
                            } else {
                                px(0.)
                            },
                        ))
                    });
                let landing_position = landing.map(|_| {
                    (
                        position.clone(),
                        self.project_scroll.clone(),
                        cx.background_executor().now(),
                    )
                });
                let width_delta = landing.map_or(px(0.), |(_, _, delta)| delta);
                let motion = landing
                    .map(|(progress, from, _)| (progress, from))
                    .or_else(|| {
                        self.project_card_motion(&key)
                            .map(|(progress, _, from)| (progress, from))
                    })
                    .map(|(progress, from)| {
                        (
                            progress,
                            from,
                            if landing.is_some() {
                                MovingCard::FolderLanding
                            } else {
                                MovingCard::Folder {
                                    background: rgb(palette.canvas).into(),
                                    border,
                                }
                            },
                        )
                    });
                let card = div()
                    .debug_selector(|| format!("project-folder-card/{id}"))
                    .relative()
                    .rounded_lg()
                    .border(px(FOLDER_BORDER))
                    .border_color(border)
                    .bg(rgb(palette.canvas))
                    .when(motion.is_some() && landing.is_none(), |card| {
                        card.border_color(gpui::transparent_black())
                            .bg(gpui::transparent_black())
                    })
                    .child(
                        div()
                            .id("folder-header")
                            .relative()
                            .when(live, |header| {
                                header.child(
                                    canvas(
                                        move |mut bounds, _, _| {
                                            bounds.origin.y += px(7.);
                                            bounds.size.height -= px(14.);
                                            headers.borrow_mut().insert(header_id, bounds);
                                        },
                                        |_, (), _, _| {},
                                    )
                                    .absolute()
                                    .inset_0(),
                                )
                            })
                            .flex()
                            .items_center()
                            .rounded_t_lg()
                            .when(!body_visible, |bar| bar.rounded_b_lg())
                            .when(body_visible, |bar| bar.border_b_1().border_color(border))
                            .bg(rgb(if highlighted {
                                palette.selection
                            } else {
                                palette.surface
                            }))
                            .p(px(4.))
                            .child(
                                button("Open folder", palette)
                                    .debug_selector(|| "project-folder-toggle".into())
                                    .tab_stop(live)
                                    .cursor(crate::grab_cursor())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(
                                            move |library, event: &gpui::MouseDownEvent, _, _| {
                                                library.catalog.folder_grab_y =
                                                    event.position.y - bounds.get().top();
                                            },
                                        ),
                                    )
                                    .on_drag(FolderDrag(id.clone()), {
                                        let library = cx.entity().downgrade();
                                        move |drag, _, _, cx| {
                                            let lift = library
                                                .update(cx, |library, cx| {
                                                    let lift = Rc::new(FolderLift {
                                                        id: drag.0.clone(),
                                                        grab_y: library.catalog.folder_grab_y,
                                                        scroll_y: library.project_scroll.offset().y,
                                                        bounds: library
                                                            .catalog
                                                            .folder_bounds
                                                            .borrow()
                                                            .clone(),
                                                        headers: library
                                                            .catalog
                                                            .folder_headers
                                                            .borrow()
                                                            .clone(),
                                                        target: RefCell::default(),
                                                        gap_bounds: Cell::default(),
                                                        gap_position: Rc::default(),
                                                        root_slot_bounds: Cell::default(),
                                                    });
                                                    library.catalog.folder_landing = None;
                                                    *library
                                                        .catalog
                                                        .folder_drag_state
                                                        .borrow_mut() = None;
                                                    library.catalog.folder_motion_scope = Some(
                                                        library
                                                            .catalog
                                                            .folders
                                                            .parents
                                                            .get(&drag.0)
                                                            .cloned(),
                                                    );
                                                    library.catalog.folder_lift =
                                                        Rc::downgrade(&lift);
                                                    cx.notify();
                                                    lift
                                                })
                                                .ok();
                                            cx.new(|_| FolderDragView { _lift: lift })
                                        }
                                    })
                                    .aria_label(if expanded {
                                        format!("Collapse {name}")
                                    } else {
                                        format!("Expand {name}")
                                    })
                                    .aria_expanded(expanded)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        rotating_chevron(openness)
                                            .size(px(14.))
                                            .flex_none()
                                            .text_color(rgb(palette.muted)),
                                    )
                                    .child(
                                        svg()
                                            .path("refract/folder.svg")
                                            .size(px(18.))
                                            .flex_none()
                                            .text_color(rgb(palette.muted)),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(name.clone()),
                                    )
                                    .on_click(cx.listener(move |library, _, window, cx| {
                                        if !live {
                                            return;
                                        }
                                        let searching =
                                            !library.project_query.read(cx).value().is_empty();
                                        if searching {
                                            library.project_query.update(cx, |input, cx| {
                                                input.set_value("", window, cx)
                                            });
                                            library.reveal_project_folder(&toggle, window, cx);
                                            cx.notify();
                                            return;
                                        }
                                        let opening =
                                            !library.catalog.expanded_folders.remove(&toggle);
                                        if opening {
                                            library.catalog.expanded_folders.insert(toggle.clone());
                                        }
                                        library.start_project_folder_slide(
                                            &toggle, opening, window, cx,
                                        );
                                        cx.notify();
                                    })),
                            )
                            .when(highlighted, |header| {
                                header.child(
                                    div()
                                        .debug_selector(|| format!("folder-nesting-target/{id}"))
                                        .flex_none()
                                        .px_2()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(palette.accent))
                                        .child("Drop to move inside")
                                        .with_animation(
                                            "nest-here",
                                            Animation::new(
                                                crate::workspace_motion::LAYOUT_DURATION,
                                            )
                                            .with_easing(crate::workspace_motion::layout_ease),
                                            |label, progress| label.opacity(progress),
                                        ),
                                )
                            })
                            .child(self.project_folder_actions(id, &name, live, palette, cx)),
                    )
                    .when(body_visible, |folder| {
                        folder.child(
                            div()
                                .when_some(frame, |body, (slide, openness)| {
                                    let extent = slide.extent.clone();
                                    body.overflow_hidden()
                                        .when_some(
                                            extent.get().map(|height| height * openness).or_else(
                                                || (expanded || project_hovered).then_some(px(0.)),
                                            ),
                                            |body, height| body.h(height),
                                        )
                                        // Freeze the closing extent so a descendant opening
                                        // inside this clip cannot make it grow again.
                                        .on_children_prepainted(move |children, _, _| {
                                            if expanded || project_hovered || extent.get().is_none()
                                            {
                                                extent.set(Some(children[0].size.height));
                                            }
                                        })
                                })
                                .id("project-folder-body")
                                .debug_selector(|| format!("project-folder-body/{id}"))
                                .child(
                                    div()
                                        .relative()
                                        .pl(px(FOLDER_BODY_INDENT))
                                        .when(grid, |body| {
                                            body.grid()
                                                .grid_cols(columns)
                                                .gap(px(16.))
                                                .pr(px(FOLDER_GRID_END_PADDING))
                                                .py_3()
                                        })
                                        .when(query.is_empty(), |body| {
                                            body.children(self.project_folder_level(
                                                Some(id.as_str()),
                                                folders,
                                                rows,
                                                slides,
                                                window,
                                                cx,
                                            ))
                                        })
                                        .children(self.project_scope_rows(
                                            rows,
                                            Some(id.as_str()),
                                            Some(live && expanded),
                                            cx,
                                        )),
                                ),
                        )
                    });
                div()
                    .id(SharedString::from(format!("project-folder-{id}")))
                    .test_support()
                    .relative()
                    .when(grid, |row| row.col_span_full())
                    .when(!grid && root_lift_width.is_none(), |row| row.my(px(8.)))
                    .when_some(root_lift_width, |row, width| {
                        // The root slot replaces the source slot while the held card
                        // continues to paint from its original horizontal position.
                        row.absolute().left(px(FOLDER_BODY_INDENT)).top_0().w(width)
                    })
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                card_bounds.set(bounds);
                                measured.borrow_mut().insert(measured_id, bounds);
                                if let Some((position, scroll, now)) = &landing_position {
                                    let top = bounds.top() - scroll.offset().y;
                                    position.set(Some(CardPosition {
                                        target: top,
                                        from: top,
                                        start: *now,
                                    }));
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(if let Some(lift) = lift.filter(|lift| lift.id == *id) {
                        // Remember the painted lift even when mouse-up occurs outside
                        // the drop surface and its drop handler does not run.
                        let top = window.mouse_position().y
                            - lift.grab_y
                            - self.project_scroll.offset().y;
                        position.set(Some(CardPosition {
                            target: top,
                            from: top,
                            start: cx.background_executor().now(),
                        }));
                        div()
                            .relative()
                            .when(show_gap, |gap| {
                                let painted = Rc::clone(lift);
                                gap.child(
                                    div().absolute().inset_0().child(SlidingCard {
                                        card: div()
                                            .debug_selector(|| "project-folder-drop-gap".into())
                                            .size_full()
                                            .relative()
                                            .opacity(if nesting_target.is_some() { 0. } else { 1. })
                                            .rounded_lg()
                                            .border_1()
                                            .border_color(rgb(palette.accent).opacity(0.55))
                                            .bg(rgb(palette.accent).opacity(0.09))
                                            .child(
                                                canvas(
                                                    move |bounds, _, _| {
                                                        painted.gap_bounds.set(Some(bounds))
                                                    },
                                                    |_, (), _, _| {},
                                                )
                                                .absolute()
                                                .inset_0(),
                                            )
                                            .into_any_element(),
                                        position: lift.gap_position.clone(),
                                        held_top: None,
                                        scroll: self.project_scroll.clone(),
                                        animate,
                                    }),
                                )
                            })
                            .child(VerticallyLiftedCard {
                                card: Some(card.into_any_element()),
                                grab_y: lift.grab_y,
                                clip: false,
                            })
                            .into_any_element()
                    } else {
                        let card = div().child(card.mr(-width_delta)).into_any_element();
                        TransitioningCard {
                            key,
                            card: if landing.is_some() {
                                card
                            } else {
                                SlidingCard {
                                    card,
                                    position,
                                    held_top: None,
                                    scroll: self.project_scroll.clone(),
                                    animate: animate && motion.is_none(),
                                }
                                .into_any_element()
                            },
                            motion,
                            geometry: self.project_card_bounds.clone(),
                            scroll: self.project_scroll.clone(),
                        }
                        .into_any_element()
                    })
                    .into_any_element()
            })
            .collect()
    }

    fn project_folder_actions(
        &self,
        id: &str,
        name: &str,
        live: bool,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let folder = id.to_owned();
        let library = cx.weak_entity();
        let open_library = library.clone();
        div()
            .id("folder-actions")
            .debug_selector(|| "project-folder-actions".into())
            .flex_none()
            .child(
                Button::new("folder-actions-toggle")
                    .when(live, |button| button.cursor_pointer())
                    .ghost()
                    .disabled(!live)
                    .small()
                    .icon(Icon::empty().path("refract/ellipsis.svg"))
                    .accessibility_label(format!("Actions for {name}"))
                    .tooltip("Folder actions")
                    // Advertise Click to AccessKit. Its synthetic mouse press
                    // opens the popover through the usual trigger handler.
                    .on_click(|_, _, app| app.stop_propagation())
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let parent = folder.clone();
                        let create_library = library.clone();
                        let rename = folder.clone();
                        let remove = folder.clone();
                        let rename_library = library.clone();
                        let remove_library = library.clone();
                        menu.min_w(px(148.))
                            .item(
                                PopupMenuItem::new("Rename")
                                    .icon(Icon::empty().path("refract/pencil.svg"))
                                    .on_click(move |_, window, app| {
                                        let _ = rename_library.update(app, |library, cx| {
                                            library.edit_project_folder(
                                                Some(rename.clone()),
                                                None,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::element(move |_, _| {
                                    div()
                                        .id("folder-delete-label")
                                        .role(Role::Label)
                                        .aria_value("Delete")
                                        .text_color(rgb(palette.error))
                                        .child("Delete")
                                })
                                .icon(
                                    Icon::empty()
                                        .path("refract/trash.svg")
                                        .text_color(rgb(palette.error)),
                                )
                                .on_click(
                                    move |_, window, app| {
                                        let _ = remove_library.update(app, |library, cx| {
                                            library.remove_project_folder(&remove, window, cx);
                                        });
                                    },
                                ),
                            )
                            .item(
                                PopupMenuItem::new("New subfolder")
                                    .icon(Icon::empty().path("refract/folder-plus.svg"))
                                    .on_click(move |_, window, app| {
                                        let _ = create_library.update(app, |library, cx| {
                                            library.edit_project_folder(
                                                None,
                                                Some(parent.clone()),
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                    })
                    .on_open_change(move |open, _, app| {
                        if *open {
                            let _ = open_library.update(app, Library::dismiss_project_menu);
                        }
                    }),
            )
    }

    fn remove_project_folder(&mut self, folder: &str, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let library = cx.weak_entity();
        let folder = folder.to_owned();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let folder = folder.clone();
            dialog
                .title(crate::dialog_title("Remove folder?"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, "Remove folder"))
                .child("Projects and subfolders in this folder will move up one level.")
                .on_ok(move |_, window, app| {
                    submit
                        .update(app, |library, cx| {
                            if library.catalog.folders.has_promotion_conflict(&folder) {
                                library.show_toast(
                                    "Rename conflicting subfolders before removing this folder.",
                                    true,
                                    window,
                                    cx,
                                );
                                return false;
                            }
                            library.update_project_folders(window, cx, |folders| {
                                folders.names.remove(&folder);
                                folders.order.retain(|id| id != &folder);
                                if let Some(parent) = folders.parents.remove(&folder) {
                                    for id in folders
                                        .members
                                        .values_mut()
                                        .chain(folders.parents.values_mut())
                                    {
                                        if *id == folder {
                                            *id = parent.clone();
                                        }
                                    }
                                } else {
                                    folders.members.retain(|_, id| id != &folder);
                                    folders.parents.retain(|_, id| id != &folder);
                                }
                            })
                        })
                        .unwrap_or(true)
                })
        });
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests;
