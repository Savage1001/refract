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
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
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
    fn path(projects: &Path) -> PathBuf {
        refract_native::profile_path::Profile::from_projects_dir(projects).project_folders_file()
    }

    pub(super) fn read(projects: &Path) -> Self {
        let mut folders: Self = File::open(Self::path(projects))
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
        let unfiltered = self.project_query.read(cx).value().is_empty();
        let root_drop = unfiltered
            && lift.can_land_at_root(window, &self.project_scroll, &self.catalog.folders);
        let nesting_target = (unfiltered && !root_drop)
            .then(|| {
                lift.nesting_target(
                    window,
                    &self.project_scroll,
                    &self.catalog.folders,
                    &self.catalog.expanded_folders,
                    &self.catalog.folder_headers.borrow(),
                    &self.catalog.folder_bounds.borrow(),
                )
                .map(str::to_owned)
            })
            .flatten();
        let mut landing_width = None;
        let mut moved_scope = None;
        let parent = self.catalog.folders.parents.get(&drag.0);
        if root_drop {
            if self.update_project_folders(window, cx, |folders| {
                folders.parents.remove(&drag.0);
            }) {
                landing_width = lift.root_slot_bounds.get().map(|slot| slot.size.width);
                moved_scope = Some(None);
            }
        } else if let Some(target) = nesting_target
            .as_deref()
            .filter(|target| parent.is_none_or(|parent| parent != target))
        {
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
        let path = ProjectFolders::path(&self.projects_dir);
        let attempted = Arc::new(folders.clone());
        self.persistence.enqueue(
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
        let unfiltered = self.project_query.read(cx).value().is_empty();
        let root_drop = unfiltered
            && lift.can_land_at_root(window, &self.project_scroll, &self.catalog.folders);
        let nesting_target = (unfiltered && !root_drop)
            .then(|| {
                lift.nesting_target(
                    window,
                    &self.project_scroll,
                    &self.catalog.folders,
                    &self.catalog.expanded_folders,
                    &self.catalog.folder_headers.borrow(),
                    &self.catalog.folder_bounds.borrow(),
                )
                .map(str::to_owned)
            })
            .flatten()
            .filter(|target| {
                self.catalog
                    .folders
                    .parents
                    .get(&lift.id)
                    .is_none_or(|parent| parent != target)
            });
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

    // Library-scope render inputs from the parent pass; see the allow on
    // project_folder_rows for the same pattern.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn project_scope_rows(
        &self,
        projects: &[&Project],
        folder: Option<&str>,
        searching: bool,
        show_date: bool,
        expanded: Option<bool>,
        preview: Option<&ProjectDropPreview>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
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

    // Library render inputs from the parent pass; no second caller would
    // reuse a parameter struct.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn project_folder_rows(
        &self,
        projects: &[&Project],
        query: &str,
        show_date: bool,
        columns: u16,
        palette: Palette,
        window: &Window,
        project_preview: Option<&ProjectDropPreview>,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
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
        let cards = std::mem::take(&mut *self.catalog.folder_bounds.borrow_mut());
        let headers = std::mem::take(&mut *self.catalog.folder_headers.borrow_mut());
        let lift = self.catalog.folder_lift.upgrade();
        let root_drop = cx.has_active_drag()
            && query.is_empty()
            && lift.as_ref().is_some_and(|lift| {
                lift.can_land_at_root(window, &self.project_scroll, &self.catalog.folders)
            });
        let nesting_target = lift
            .as_ref()
            .filter(|_| cx.has_active_drag() && query.is_empty() && !root_drop)
            .and_then(|lift| {
                lift.nesting_target(
                    window,
                    &self.project_scroll,
                    &self.catalog.folders,
                    &self.catalog.expanded_folders,
                    &headers,
                    &cards,
                )
                .filter(|target| {
                    self.catalog
                        .folders
                        .parents
                        .get(&lift.id)
                        .is_none_or(|parent| parent != target)
                })
            });
        let folders = self.catalog.folders.ordered_folders();
        self.project_folder_level(
            None,
            &folders,
            projects,
            query,
            show_date,
            columns,
            palette,
            &slides,
            nesting_target,
            root_drop,
            window,
            project_preview,
            cx,
        )
    }

    // Folder-tree recursion inputs shared with the rows render pass; see
    // the too_many_arguments allow on project_folder_rows.
    #[allow(clippy::too_many_arguments)]
    fn project_folder_level(
        &self,
        parent: Option<&str>,
        folders: &[(&String, &String)],
        projects: &[&Project],
        query: &str,
        show_date: bool,
        columns: u16,
        palette: Palette,
        slides: &HashMap<String, ProjectFolderSlide>,
        nesting_target: Option<&str>,
        root_drop: bool,
        window: &Window,
        project_preview: Option<&ProjectDropPreview>,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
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
            // Keep the destination under the pointer when switching from an active reorder.
            let target = if root_drop {
                None
            } else if nesting_target.is_some() {
                lift.target.borrow().clone()
            } else {
                lift.landing(window, &self.project_scroll, parents)
            };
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
                                                projects,
                                                query,
                                                show_date,
                                                columns,
                                                palette,
                                                slides,
                                                nesting_target,
                                                root_drop,
                                                window,
                                                project_preview,
                                                cx,
                                            ))
                                        })
                                        .children(self.project_scope_rows(
                                            projects,
                                            Some(id.as_str()),
                                            !query.is_empty(),
                                            show_date,
                                            Some(live && expanded),
                                            project_preview,
                                            palette,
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
mod tests {
    use super::*;
    use crate::{initialize_app, workspace_motion::LAYOUT_DURATION};
    use gpui::{
        Modifiers, MouseButton, TestAppContext, VisualTestContext, point, test::TestWindowExt as _,
    };
    use gpui_component::Root;
    use refract_native::{create_project, list_projects};
    use std::time::Duration;

    fn advance(cx: &mut VisualTestContext, duration: Duration) {
        cx.executor().advance_clock(duration);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
    }

    #[gpui::test]
    fn project_folders_slide_when_switching_library_views(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let member = create_project(
            &projects,
            "A longer project title that wraps onto another line in the grid",
        )
        .unwrap();
        let first = create_project(&projects, "First project").unwrap();
        let second = create_project(&projects, "Second project").unwrap();
        save_catalog(
            &ProjectFolders::path(&projects),
            &ProjectFolders {
                names: BTreeMap::from([
                    ("papers".into(), "Papers".into()),
                    ("archive".into(), "Z Archive".into()),
                ]),
                members: BTreeMap::from([(member.id.clone(), "papers".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|_, app| app.set_reduce_motion(false));
        cx.simulate_resize(gpui::size(px(1024.), px(900.)));
        cx.refresh().unwrap();
        let header = cx.update(|window, _| window.find("project-folder-papers").bounds().origin);
        cx.simulate_click(header + point(px(28.), px(20.)), Modifiers::none());
        advance(cx, LAYOUT_DURATION);

        let top = |cx: &mut VisualTestContext| {
            cx.debug_bounds("project-folder-card/archive")
                .unwrap()
                .top()
        };
        let card = |cx: &mut VisualTestContext, id: &str| {
            cx.update(|window, _| window.find(id.to_owned()).bounds())
        };
        let switch = |cx: &mut VisualTestContext, label| {
            let button = cx.debug_bounds(label).unwrap().center();
            cx.simulate_click(button, Modifiers::none());
            cx.refresh().unwrap();
        };
        let contents = |cx: &mut VisualTestContext, id: &str| {
            cx.update(|window, _| {
                [
                    window.find(format!("project-title/{id}")).bounds(),
                    window.find(format!("project-created-{id}")).bounds(),
                    window.find(format!("project-footer/{id}")).bounds(),
                ]
            })
        };
        let check_frame = |cx: &mut VisualTestContext| {
            let first_bounds = card(cx, &first.id);
            let second_bounds = card(cx, &second.id);
            let member_bounds = card(cx, &member.id);
            let panel = cx.update(|_, app| {
                let view = library.read(app);
                let mut bounds =
                    view.project_card_bounds.measured.borrow()[&CardKey::Folder("papers".into())];
                bounds.origin += view.project_scroll.offset();
                bounds
            });
            assert!(!first_bounds.intersects(&second_bounds));
            assert!(
                member_bounds.bottom() <= panel.bottom(),
                "{member_bounds:?} {panel:?}"
            );
            assert!(panel.bottom() <= top(cx));
            for (id, bounds) in [
                (&first.id, first_bounds),
                (&second.id, second_bounds),
                (&member.id, member_bounds),
            ] {
                for content in contents(cx, id) {
                    assert!(
                        content.left() >= bounds.left()
                            && content.top() >= bounds.top()
                            && content.right() <= bounds.right()
                            && content.bottom() <= bounds.bottom(),
                        "{bounds:?} {content:?}"
                    );
                }
            }
            [first_bounds, second_bounds]
        };
        for label in ["Grid", "List"] {
            let start = top(cx);
            let source = check_frame(cx);
            let title = contents(cx, &member.id)[0];
            switch(cx, label);
            assert_eq!(top(cx), start);
            assert_eq!(check_frame(cx), source);
            assert_eq!(contents(cx, &member.id)[0].size.height, title.size.height);
            let frames: Vec<_> = (0..8)
                .map(|_| {
                    advance(cx, LAYOUT_DURATION / 8);
                    (top(cx), check_frame(cx))
                })
                .collect();
            let end = top(cx);
            let end_title = contents(cx, &member.id)[0];
            assert_ne!(title.size.height, end_title.size.height);
            let between = |start: Pixels, middle: Pixels, end: Pixels| {
                start.min(end) < middle && middle < start.max(end)
            };
            assert!(frames.iter().any(|(top, _)| between(start, *top, end)));
            let destination = frames.last().unwrap().1;
            for (index, (start, end)) in source.into_iter().zip(destination).enumerate() {
                assert!(frames.iter().any(|(_, cards)| between(
                    start.size.width,
                    cards[index].size.width,
                    end.size.width
                )));
                assert!(frames.iter().any(|(_, cards)| between(
                    start.size.height,
                    cards[index].size.height,
                    end.size.height
                )));
            }
            let rightmost = |[first, second]: [Bounds<Pixels>; 2]| first.left().max(second.left());
            assert!(frames.iter().any(|(_, cards)| between(
                rightmost(source),
                rightmost(*cards),
                rightmost(destination)
            )));
        }

        switch(cx, "Grid");
        advance(cx, LAYOUT_DURATION * 3 / 4);
        let reversing = check_frame(cx);
        let reversing_contents = contents(cx, &first.id);
        cx.executor().advance_clock(LAYOUT_DURATION * 3 / 8);
        // Dispatch the reversal without pointer events that can draw a frame first.
        cx.update(|window, app| {
            library.update(app, |view, cx| view.change_library_view(false, window, cx));
        });
        cx.refresh().unwrap();
        assert_eq!(check_frame(cx), reversing);
        assert_eq!(contents(cx, &first.id), reversing_contents);
        for _ in 0..8 {
            advance(cx, LAYOUT_DURATION / 8);
            check_frame(cx);
        }

        cx.update(|_, app| app.set_reduce_motion(true));
        let list_top = top(cx);
        let list_card = card(cx, &first.id);
        switch(cx, "Grid");
        let grid_top = top(cx);
        let grid_card = card(cx, &first.id);
        assert_ne!(list_top, grid_top);
        assert_ne!(list_card.size, grid_card.size);
        advance(cx, LAYOUT_DURATION / 2);
        assert_eq!(top(cx), grid_top);
        assert_eq!(card(cx, &first.id), grid_card);
    }

    #[test]
    fn nested_folder_paths_and_promotion_conflicts() {
        let mut folders: ProjectFolders = serde_json::from_str(
            r#"{"names":{"research":"Research","root-drafts":"drafts"},"members":{}}"#,
        )
        .unwrap();
        assert!(folders.parents.is_empty());
        folders.names.insert("drafts".into(), "Drafts".into());
        folders.parents.insert("drafts".into(), "research".into());
        assert_eq!(folders.display_path("drafts"), "Research / Drafts");
        assert_eq!(folders.display_path("root-drafts"), "drafts");
        assert!(folders.has_promotion_conflict("research"));
        folders.reorder("drafts", "root-drafts");
        assert!(folders.order.is_empty());
        folders.names.insert("root-drafts".into(), "Archive".into());
        assert!(!folders.has_promotion_conflict("research"));
    }

    #[test]
    fn folder_catalog_recovers_unreachable_folders_and_projects() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let folders = ProjectFolders {
            names: BTreeMap::from([
                ("a".into(), "Alpha".into()),
                ("b".into(), "Beta".into()),
                ("c".into(), "Child".into()),
                ("d".into(), "Detached".into()),
            ]),
            parents: BTreeMap::from([
                ("a".into(), "b".into()),
                ("b".into(), "a".into()),
                ("c".into(), "a".into()),
                ("d".into(), "missing".into()),
                ("missing".into(), "a".into()),
            ]),
            members: BTreeMap::from([
                ("visible".into(), "c".into()),
                ("orphan".into(), "missing".into()),
            ]),
            ..Default::default()
        };
        save_catalog(&ProjectFolders::path(&projects), &folders).unwrap();
        let recovered = ProjectFolders::read(&projects);
        assert_eq!(recovered.display_path("c"), "Beta / Alpha / Child");
        assert_eq!(recovered.display_path("d"), "Detached");
        assert_eq!(recovered.members["visible"], "c");
        assert!(!recovered.members.contains_key("orphan"));
        assert!(!recovered.parents.contains_key("missing"));
    }

    #[test]
    fn rendered_order_lists_expanded_folder_cards_before_root_cards() {
        let profile = tempfile::tempdir().unwrap();
        let projects_dir = profile.path().join("projects");
        let in_expanded = create_project(&projects_dir, "In expanded").unwrap();
        let in_subfolder = create_project(&projects_dir, "In subfolder").unwrap();
        let in_collapsed_subfolder =
            create_project(&projects_dir, "In collapsed subfolder").unwrap();
        let in_collapsed = create_project(&projects_dir, "In collapsed").unwrap();
        let root = create_project(&projects_dir, "Root").unwrap();
        let folders = ProjectFolders {
            names: BTreeMap::from([
                ("alpha".into(), "Alpha".into()),
                ("child".into(), "Child".into()),
                ("hiddensub".into(), "Hidden subfolder".into()),
                ("hidden".into(), "Hidden".into()),
            ]),
            parents: BTreeMap::from([
                ("child".into(), "alpha".into()),
                ("hiddensub".into(), "alpha".into()),
            ]),
            members: BTreeMap::from([
                (in_expanded.id.clone(), "alpha".into()),
                (in_subfolder.id.clone(), "child".into()),
                (in_collapsed_subfolder.id.clone(), "hiddensub".into()),
                (in_collapsed.id.clone(), "hidden".into()),
            ]),
            ..Default::default()
        };
        // Sort order interleaves hidden projects between rendered ones.
        let visible: Vec<&Project> = vec![
            &in_collapsed,
            &root,
            &in_collapsed_subfolder,
            &in_subfolder,
            &in_expanded,
        ];
        let expanded: HashSet<String> = ["alpha".into(), "child".into()].into_iter().collect();
        assert_eq!(
            folders.rendered_order(&visible, &expanded, false),
            [
                in_subfolder.id.clone(),
                in_expanded.id.clone(),
                root.id.clone()
            ]
        );
        assert_eq!(
            folders.rendered_order(&visible, &expanded, true),
            visible
                .iter()
                .map(|project| project.id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[gpui::test]
    fn dragging_expanded_folder_moves_card_and_marks_saved_order(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let member = create_project(&projects, "Folder member").unwrap();
        let names: BTreeMap<String, String> = BTreeMap::from([
            ("alpha".into(), "Alpha".into()),
            ("beta".into(), "Beta".into()),
            ("child".into(), "Child".into()),
            ("gamma".into(), "Gamma".into()),
        ]);
        save_catalog(
            &ProjectFolders::path(&projects),
            &ProjectFolders {
                names,
                parents: BTreeMap::from([("child".into(), "alpha".into())]),
                members: BTreeMap::from([(member.id, "alpha".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        let center = |cx: &mut VisualTestContext, id| {
            cx.update(|window, _| window.find(id).bounds().center())
        };
        let start = center(cx, "project-folder-alpha");
        cx.simulate_click(start, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        let start_card = cx.debug_bounds("project-folder-card/alpha").unwrap();
        let gamma = cx.debug_bounds("project-folder-card/gamma").unwrap();
        let end = gamma.center();
        let child = center(cx, "project-folder-child");
        cx.simulate_mouse_down(child, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-folder-drop-gap").is_none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(ProjectFolders::read(&projects).order.is_empty());

        assert!(start.y < end.y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let lifted = cx.debug_bounds("project-folder-card/alpha").unwrap();
        let translation_error = lifted.top() - start_card.top() - (end.y - start.y);
        assert!(translation_error.abs() <= px(1.), "{translation_error:?}");
        assert_eq!(lifted.size, start_card.size);
        assert!(cx.debug_bounds("project-folder-drop-gap").is_some());
        let release_top = lifted.top();
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(
            (cx.debug_bounds("project-folder-card/alpha").unwrap().top() - release_top).abs()
                <= px(1.)
        );
        advance(cx, Duration::from_secs(1));
        assert!(center(cx, "project-folder-alpha").y > center(cx, "project-folder-gamma").y);
        assert_eq!(
            ProjectFolders::read(&projects).order,
            ["beta", "child", "gamma", "alpha"]
        );

        let gamma_toggle = center(cx, "project-folder-gamma");
        cx.simulate_click(gamma_toggle, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        let start =
            cx.debug_bounds("project-folder-card/alpha").unwrap().origin + point(px(30.), px(16.));
        let gamma = cx.debug_bounds("project-folder-card/gamma").unwrap();
        let edge = point(gamma.center().x, gamma.top() + px(3.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(edge, MouseButton::Left, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        assert!(cx.debug_bounds("project-folder-drop-gap").is_some());
        // The reorder gap has displaced Gamma. Continue into the header's
        // original center, as a pointer traveling towards Gamma would.
        let end = point(gamma.center().x, gamma.top() + px(17.));
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let released = cx.debug_bounds("project-folder-card/alpha").unwrap();
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let landed = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!((landed.top() - released.top()).abs() <= px(1.));
        assert!((landed.left() - released.left()).abs() <= px(1.));
        assert!((landed.right() - released.right()).abs() <= px(1.));
        let folders = ProjectFolders::read(&projects);
        assert_eq!(folders.parents["alpha"], "gamma");
        assert_eq!(folders.parents["child"], "alpha");
        assert!(!folders.can_nest("gamma", "child"));

        advance(cx, LAYOUT_DURATION / 2);
        let moving = cx.debug_bounds("project-folder-card/alpha").unwrap();
        advance(cx, Duration::from_secs(1));
        let settled = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!(settled.size.width < moving.size.width);
        assert!(moving.size.width < landed.size.width);
        let destination = cx.debug_bounds("project-folder-card/gamma").unwrap();
        assert!(settled.top() > destination.top());
        assert!(settled.left() > landed.left());

        let start = settled.origin + point(px(30.), px(16.));
        let outside = point(start.x, px(30.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let held = cx.debug_bounds("project-folder-card/alpha").unwrap();
        cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let returning = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!((returning.top() - held.top()).abs() <= px(1.));
        advance(cx, Duration::from_secs(1));
        let restored = cx.debug_bounds("project-folder-card/alpha").unwrap();
        let slot = cx.update(|_, app| library.read(app).catalog.folder_bounds.borrow()["alpha"]);
        assert!((restored.top() - returning.top()).abs() > px(1.));
        assert!((restored.top() - slot.top()).abs() <= px(1.));
        assert_eq!(restored.left(), settled.left());
        assert_eq!(restored.size, settled.size);
        assert_eq!(ProjectFolders::read(&projects).parents["alpha"], "gamma");

        let start = restored.origin + point(px(30.), px(16.));
        let end = start + point(px(0.), px(24.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let lifted = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!(lifted.top() > restored.top());
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(!cx.update(|_, app| app.has_active_drag()));
        assert_eq!(cx.debug_bounds("project-folder-card/alpha"), Some(lifted));
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        assert_eq!(cx.debug_bounds("project-folder-card/alpha"), Some(restored));
        assert_eq!(ProjectFolders::read(&projects).parents["alpha"], "gamma");

        let start = restored.origin + point(px(30.), px(16.));
        let bottom = cx.update(|_, app| library.read(app).project_scroll.bounds().bottom());
        let root = point(start.x, bottom - px(5.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let root_slot = cx.debug_bounds("project-folder-root-drop-slot").unwrap();
        let root = root_slot.center();
        cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-folder-root-drop-slot"),
            Some(root_slot)
        );
        let held = cx.debug_bounds("project-folder-card/alpha").unwrap();
        cx.simulate_mouse_up(root, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-folder-root-drop-slot").is_none());
        let released = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!((released.origin - held.origin).magnitude() <= 1.);
        assert!(
            (released.size.width - held.size.width).abs() <= px(1.),
            "released width {:?}, held width {:?}, slot width {:?}",
            released.size.width,
            held.size.width,
            root_slot.size.width
        );
        advance(cx, Duration::from_secs(1));
        let promoted = cx.debug_bounds("project-folder-card/alpha").unwrap();
        assert!(
            (promoted.origin - root_slot.origin).magnitude() <= 1.,
            "promoted origin {:?}, slot origin {:?}",
            promoted.origin,
            root_slot.origin
        );
        assert!((promoted.size.width - root_slot.size.width).abs() <= px(1.));
        let saved = ProjectFolders::read(&projects);
        assert!(!saved.parents.contains_key("alpha"));
        assert_eq!(saved.parents["child"], "alpha");

        let alpha = cx.debug_bounds("project-folder-card/alpha").unwrap();
        let edge = point(alpha.center().x, alpha.top() + px(3.));
        let beta = center(cx, "project-folder-beta");
        cx.simulate_mouse_down(beta, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(edge, MouseButton::Left, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        let body = cx.debug_bounds("project-folder-body/alpha").unwrap();
        let target = point(body.left() + px(4.), body.center().y);
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("folder-nesting-target/alpha").is_some());
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert_eq!(ProjectFolders::read(&projects).parents["beta"], "alpha");

        advance(cx, Duration::from_secs(1));
        let (gamma, beta) = cx.update(|_, app| {
            let headers = library.read(app).catalog.folder_headers.borrow();
            (headers["gamma"].center(), headers["beta"].center())
        });
        cx.simulate_mouse_down(gamma, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(beta, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("folder-nesting-target/alpha").is_none());
        cx.simulate_mouse_up(beta, MouseButton::Left, Modifiers::none());
        assert!(
            !ProjectFolders::read(&projects)
                .parents
                .contains_key("gamma")
        );
    }

    #[gpui::test]
    fn project_folder_and_project_stay_aligned_during_collapse(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let member = create_project(&projects, "Paper in a folder").unwrap();
        let following = create_project(&projects, "Following project").unwrap();
        save_catalog(
            &ProjectFolders::path(&projects),
            &ProjectFolders {
                names: BTreeMap::from([
                    ("papers".into(), "Papers".into()),
                    ("research".into(), "Research".into()),
                    ("archive".into(), "Z Archive".into()),
                ]),
                parents: BTreeMap::from([("papers".into(), "research".into())]),
                members: BTreeMap::from([(member.id.clone(), "papers".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.catalog.expanded_folders.insert("research".into());
                view.catalog.expanded_folders.insert("papers".into());
                cx.notify();
            })
        });

        for grid in [false, true] {
            cx.update(|_, app| {
                app.set_reduce_motion(false);
                library.update(app, |view, cx| {
                    view.set_library_grid(grid, cx);
                    view.catalog.expanded_folders.insert("papers".into());
                    view.catalog.folder_motion_scope = Some(None);
                    cx.notify();
                });
            });
            cx.refresh().unwrap();
            advance(cx, LAYOUT_DURATION);

            let positions = |cx: &mut VisualTestContext| {
                let folder = cx
                    .debug_bounds("project-folder-card/archive")
                    .unwrap()
                    .top();
                let project =
                    cx.update(|window, _| window.find(following.id.clone()).bounds().top());
                (folder, project)
            };
            let (open_folder, open_project) = positions(cx);
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.catalog.expanded_folders.remove("papers");
                    view.start_project_folder_slide("papers", false, window, cx);
                    cx.notify();
                });
            });
            cx.refresh().unwrap();
            advance(cx, LAYOUT_DURATION / 2);
            let (closing_folder, closing_project) = positions(cx);
            assert!(closing_project < open_project);
            assert!(
                ((open_folder - closing_folder) - (open_project - closing_project)).abs() <= px(1.)
            );
            advance(cx, LAYOUT_DURATION);
        }
    }

    #[gpui::test]
    fn project_folder_disclosure_animates_list_and_grid(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let member = create_project(&projects, "Paper in a folder").unwrap();
        let following = create_project(&projects, "Following project").unwrap();
        save_catalog(
            &ProjectFolders::path(&projects),
            &ProjectFolders {
                names: BTreeMap::from([
                    ("papers".into(), "Papers".into()),
                    ("research".into(), "Research".into()),
                ]),
                parents: BTreeMap::from([("papers".into(), "research".into())]),
                members: BTreeMap::from([(member.id.clone(), "papers".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.catalog.expanded_folders.insert("research".into());
                cx.notify();
            })
        });

        for grid in [false, true] {
            cx.update(|_, app| {
                app.set_reduce_motion(false);
                library.update(app, |view, cx| view.set_library_grid(grid, cx));
            });
            cx.refresh().unwrap();
            let toggle = cx
                .update(|window, _| window.find("project-folder-papers").bounds().origin)
                + point(px(30.), px(16.));
            let body = "project-folder-body/papers";
            let following_top = |cx: &mut VisualTestContext| {
                cx.update(|window, _| window.find(following.id.clone()).bounds().top())
            };
            let closed_top = following_top(cx);

            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert_eq!(cx.debug_bounds(body).unwrap().size.height, px(0.));
            advance(cx, LAYOUT_DURATION / 2);
            let opening_top = following_top(cx);
            assert!(opening_top > closed_top);
            let opening_height = cx.debug_bounds(body).unwrap().size.height;
            let parent_toggle = cx
                .debug_bounds("project-folder-card/research")
                .unwrap()
                .origin
                + point(px(30.), px(16.));
            cx.simulate_click(parent_toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert_eq!(cx.debug_bounds(body).unwrap().size.height, opening_height);
            let parent_body = "project-folder-body/research";
            let parent_height = cx.debug_bounds(parent_body).unwrap().size.height;
            advance(cx, LAYOUT_DURATION / 8);
            assert!(cx.debug_bounds(parent_body).unwrap().size.height < parent_height);
            advance(cx, LAYOUT_DURATION / 8);
            let expected = parent_height * (1. - crate::workspace_motion::layout_ease(0.25));
            assert!((cx.debug_bounds(parent_body).unwrap().size.height - expected).abs() <= px(1.));
            let opening_height = cx.debug_bounds(body).unwrap().size.height;
            cx.simulate_click(parent_toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert_eq!(cx.debug_bounds(body).unwrap().size.height, opening_height);
            advance(cx, LAYOUT_DURATION);
            let open_top = following_top(cx);
            assert!(open_top > opening_top);

            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert!((following_top(cx) - open_top).abs() <= px(1.));
            cx.update(|window, _| {
                assert!(
                    !gpui::base::test_support::snapshots(window)
                        .iter()
                        .any(|node| node.label() == Some("Open Paper in a folder"))
                );
            });
            advance(cx, LAYOUT_DURATION / 2);
            let closing_top = following_top(cx);
            assert!(closed_top < closing_top && closing_top < open_top);
            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert!((following_top(cx) - closing_top).abs() <= px(1.));
            advance(cx, LAYOUT_DURATION);
            assert_eq!(following_top(cx), open_top);

            cx.update(|_, app| app.set_reduce_motion(true));
            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert!(cx.debug_bounds(body).is_none());
            assert_eq!(following_top(cx), closed_top);

            cx.update(|_, app| app.set_reduce_motion(false));
            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert_eq!(cx.debug_bounds(body).unwrap().size.height, px(0.));
            cx.update(|window, app| {
                let focus = library.read(app).project_focus[&following.id].open.clone();
                window.focus(&focus, app);
            });
            cx.refresh().unwrap();
            cx.simulate_keystrokes("shift-tab");
            cx.refresh().unwrap();
            cx.update(|window, app| {
                assert!(
                    library.read(app).project_focus[&member.id]
                        .open
                        .contains_focused(window, app)
                );
            });
            assert_eq!(following_top(cx), open_top);

            cx.update(|_, app| app.set_reduce_motion(true));
            cx.simulate_click(toggle, Modifiers::none());
            cx.refresh().unwrap();
            assert!(cx.debug_bounds(body).is_none());
        }

        cx.update(|_, app| app.set_reduce_motion(false));
        let toggle = cx.update(|window, _| window.find("project-folder-papers").bounds().origin)
            + point(px(30.), px(16.));
        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        advance(cx, LAYOUT_DURATION / 8);
        let following_bounds = |cx: &mut VisualTestContext| {
            cx.update(|window, _| window.find(following.id.clone()).bounds())
        };
        let row = following_bounds(cx);
        let hit = point(row.center().x, row.top() + px(6.));
        cx.simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
        advance(cx, LAYOUT_DURATION);
        assert_eq!(following_bounds(cx), row);
        cx.simulate_mouse_up(
            point(px(-5.), px(-5.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        advance(cx, LAYOUT_DURATION / 8);
        let row = following_bounds(cx);
        assert!(row.top() > hit.y);

        let hit = point(row.center().x, row.top() + px(6.));
        cx.simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
        advance(cx, LAYOUT_DURATION);
        assert_eq!(following_bounds(cx), row);
        cx.simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            assert_eq!(
                library.read(app).selection.as_ref().unwrap().project.id,
                following.id
            )
        });
    }

    #[gpui::test]
    fn project_menu_moves_project_out_of_nested_folder(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut library = Library::new(projects.clone(), window, cx);
                assert!(library.update_project_folders(window, cx, |folders| {
                    folders.names.insert("research".into(), "Research".into());
                    folders.names.insert("drafts".into(), "Drafts".into());
                    folders.parents.insert("drafts".into(), "research".into());
                }));
                assert!(library.move_project_to_folder(
                    &project.id,
                    Some("drafts".into()),
                    window,
                    cx
                ));
                library
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let actions = cx.debug_bounds("project-actions-toggle").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(actions.center(), app));
        cx.refresh().unwrap();
        cx.simulate_click(actions.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        let move_out = cx.debug_bounds("Move out of folder").unwrap();
        cx.simulate_click(move_out.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();

        let stored = ProjectFolders::read(&projects);
        assert!(!stored.members.contains_key(&project.id));
        assert_eq!(stored.parents["drafts"], "research");
        assert_eq!(list_projects(&projects).unwrap().len(), 1);
    }

    #[gpui::test]
    fn project_drag_tracks_the_cursor_and_lands_in_a_folder(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Draft").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.update_project_folders(window, cx, |folders| {
                    folders.names.insert("drafts".into(), "Drafts".into());
                    folders.names.insert("papers".into(), "Papers".into());
                    folders.members.insert(project.id.clone(), "drafts".into());
                }));
                view.catalog.expanded_folders.insert("drafts".into());
            });
        });
        cx.refresh().unwrap();

        let row = cx.update(|window, _| window.find(project.id.clone()).bounds());
        let start = point(row.left() + px(40.), row.center().y);
        let pickup = start + point(px(12.), px(0.));
        let folder =
            cx.update(|_, app| library.read(app).catalog.folder_headers.borrow()["papers"]);
        let source = cx.debug_bounds("project-folder-card/drafts").unwrap();
        assert!(cx.debug_bounds("project-folder-body/papers").is_none());
        let target = point(folder.left() + px(90.), folder.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(pickup, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-drop-slot").is_none());
        let lifted = cx.debug_bounds("project-drag-card").unwrap();
        assert!(lifted.size.width < px(180.));
        assert!((lifted.origin - pickup).magnitude() < 1.);

        advance(cx, Duration::from_millis(75));
        let held = cx.debug_bounds("project-drag-card").unwrap();
        assert!(held.size.width > lifted.size.width && held.size.width < px(180.));
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let over_folder = cx.debug_bounds("project-drag-card").unwrap();
        assert!((over_folder.origin - target - (held.origin - pickup)).magnitude() < 1.);

        let body = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert_eq!(body.size.height, px(0.));
        assert!(
            cx.debug_bounds("project-folder-card/drafts")
                .unwrap()
                .size
                .height
                < source.size.height
        );
        assert_eq!(
            ProjectFolders::read(&projects).members[&project.id],
            "drafts"
        );
        advance(cx, Duration::from_millis(50));
        let preview_body = cx.debug_bounds("project-folder-body/papers").unwrap();
        let slot = cx.debug_bounds("project-drop-slot").unwrap();
        assert!(preview_body.size.height > body.size.height);
        assert!(preview_body.size.height < slot.size.height);
        let released = cx.debug_bounds("project-drag-card").unwrap();
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let landed = cx.debug_bounds("project-drag-card").unwrap();
        assert!((landed.origin - released.origin).magnitude() <= 1.);
        assert_eq!(landed.size, released.size);
        let opening = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!((opening.size.height - preview_body.size.height).abs() <= px(1.));
        assert_eq!(
            ProjectFolders::read(&projects).members[&project.id],
            "papers"
        );
        advance(cx, Duration::from_millis(90));
        let landing = cx.debug_bounds("project-drag-card").unwrap();
        assert!(landing.size.width > released.size.width);
        assert!(landing.size.width < slot.size.width);
        assert!(
            cx.debug_bounds("project-folder-body/papers")
                .unwrap()
                .size
                .height
                > opening.size.height
        );
        assert!(
            (landing.center() - slot.center()).magnitude()
                < (released.center() - slot.center()).magnitude()
        );
        cx.executor().advance_clock(Duration::from_millis(135));
        cx.simulate_resize(gpui::size(px(1000.), px(900.)));
        cx.refresh().unwrap();
        let landing = cx.debug_bounds("project-drag-card").unwrap();
        let resized_slot = cx.debug_bounds("project-drop-slot").unwrap();
        assert_ne!(resized_slot.size.width, slot.size.width);
        assert!((landing.origin - resized_slot.origin).magnitude() < 1.);
        assert!((landing.size.width - resized_slot.size.width).abs() < px(1.));
        assert!((landing.size.height - resized_slot.size.height).abs() < px(1.));
        advance(cx, Duration::from_millis(25));
        assert!(cx.debug_bounds("project-drag-card").is_none());
        assert!(cx.debug_bounds("project-drop-slot").is_none());

        let row = cx.update(|window, _| window.find(project.id.clone()).bounds());
        let start = point(row.left() + px(40.), row.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            start + point(px(12.), px(0.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.refresh().unwrap();
        let folder = cx.debug_bounds("project-folder-card/papers").unwrap();
        let outside = point(folder.left() + px(90.), folder.bottom() + px(20.));
        assert!(cx.debug_bounds("project-drag-card").unwrap().size.width < px(180.));
        cx.update(|_, app| app.set_reduce_motion(true));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-drag-card").unwrap().size.width,
            px(180.)
        );
        cx.update(|_, app| app.set_reduce_motion(false));
        cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let smaller = cx.debug_bounds("project-folder-card/papers").unwrap();
        let slot = cx.debug_bounds("project-drop-slot").unwrap();
        assert!(smaller.size.height < folder.size.height);
        assert!(slot.top() >= smaller.bottom());
        assert_eq!(
            ProjectFolders::read(&projects).members[&project.id],
            "papers"
        );

        let root = slot.center();
        cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("project-drop-slot"), Some(slot));
        let held = cx.debug_bounds("project-drag-card").unwrap();
        assert_eq!(held.size.width, px(180.));

        cx.simulate_mouse_up(root, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("project-drag-card"), Some(held));
        assert!(
            !ProjectFolders::read(&projects)
                .members
                .contains_key(&project.id)
        );
        advance(cx, Duration::from_millis(90));
        let landing = cx.debug_bounds("project-drag-card").unwrap();
        assert!(landing.size.width > held.size.width);
        assert!(landing.size.width < slot.size.width);
        assert!((landing.center() - root).magnitude() < (held.center() - root).magnitude());
        advance(cx, Duration::from_millis(160));
        assert!(cx.debug_bounds("project-drag-card").is_none());
        assert!(cx.debug_bounds("project-drop-slot").is_none());
    }

    #[gpui::test]
    fn project_hover_reverses_a_closing_folder(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let moving = create_project(&projects, "Draft").unwrap();
        let resident = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = Library::new(projects.clone(), window, cx);
                assert!(view.update_project_folders(window, cx, |folders| {
                    folders.names.insert("papers".into(), "Papers".into());
                    folders.members.insert(resident.id.clone(), "papers".into());
                }));
                view.catalog.expanded_folders.insert("papers".into());
                view
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();

        let full = cx.debug_bounds("project-folder-body/papers").unwrap();
        let header = cx.debug_bounds("project-folder-toggle").unwrap();
        cx.simulate_click(header.center(), Modifiers::none());
        advance(cx, LAYOUT_DURATION / 4);
        let closing = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!(closing.size.height > px(0.) && closing.size.height < full.size.height);

        let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
        let start = point(row.left() + px(40.), row.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            start + point(px(12.), px(0.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(header.center(), MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let reversed = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!((reversed.size.height - closing.size.height).abs() <= px(1.));
        advance(cx, LAYOUT_DURATION / 4);
        let opening = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!(opening.size.height > reversed.size.height);
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(!cx.update(|_, app| app.has_active_drag()));
        let returning = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!((returning.size.height - opening.size.height).abs() <= px(1.));
        advance(cx, LAYOUT_DURATION / 4);
        let closing = cx.debug_bounds("project-folder-body/papers").unwrap();
        assert!(closing.size.height < returning.size.height);
        cx.simulate_mouse_up(header.center(), MouseButton::Left, Modifiers::none());
        advance(cx, Duration::from_secs(1));
        assert!(cx.debug_bounds("project-folder-body/papers").is_none());
        assert!(
            !ProjectFolders::read(&projects)
                .members
                .contains_key(&moving.id)
        );
    }

    #[gpui::test]
    fn grid_project_drop_stays_in_the_previewed_folder_after_the_source_shrinks(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let moving = create_project(&projects, "Draft").unwrap();
        let resident = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let mut view = Library::new(projects.clone(), window, cx);
                view.set_library_grid(true, cx);
                assert!(view.update_project_folders(window, cx, |folders| {
                    folders.names.insert("drafts".into(), "Drafts".into());
                    folders.names.insert("papers".into(), "Papers".into());
                    folders.members.insert(moving.id.clone(), "drafts".into());
                    folders.members.insert(resident.id.clone(), "papers".into());
                }));
                view.catalog
                    .expanded_folders
                    .extend(["drafts".into(), "papers".into()]);
                view
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
        let papers = cx.debug_bounds("project-folder-card/papers").unwrap();
        let target = point(papers.left() + px(90.), papers.bottom() - px(20.));
        cx.simulate_mouse_down(row.center(), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            row.center() + point(px(15.), px(0.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let folder = cx.debug_bounds("project-folder-card/papers").unwrap();
        assert!(!folder.contains(&target));
        let slot = cx.debug_bounds("project-drop-slot").unwrap();
        assert!(folder.contains(&slot.center()));

        let release = target + point(px(0.), px(4.));
        cx.simulate_mouse_move(release, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("project-drop-slot"), Some(slot));
        let held = cx.debug_bounds("project-drag-card").unwrap();
        cx.simulate_mouse_up(release, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let released = cx.debug_bounds("project-drag-card").unwrap();
        assert!((released.origin - held.origin).magnitude() <= 1.);
        assert_eq!(released.size, held.size);
        assert_eq!(
            ProjectFolders::read(&projects).members[&moving.id],
            "papers"
        );

        advance(cx, Duration::from_millis(90));
        let expanding = cx.debug_bounds("project-drag-card").unwrap();
        assert!(expanding.size.height > held.size.height);
        assert!(expanding.size.height < slot.size.height);
        advance(cx, Duration::from_millis(160));
        assert!(cx.debug_bounds("project-drag-card").is_none());
        let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
        assert!((row.origin - slot.origin).magnitude() <= 1.);
        assert_eq!(row.size, slot.size);
    }

    #[gpui::test]
    fn project_folders_group_multiple_projects_without_moving_their_files(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let first = create_project(&projects, "First").unwrap();
        let second = create_project(&projects, "Second").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.update_project_folders(window, cx, |folders| {
                    folders.names.insert("papers".into(), "Papers".into());
                }));
                for project in [&first, &second] {
                    assert!(view.move_project_to_folder(
                        &project.id,
                        Some("papers".into()),
                        window,
                        cx
                    ));
                }
            });
        });
        for grid in [true, false] {
            cx.update(|_, app| library.update(app, |view, cx| view.set_library_grid(grid, cx)));
            cx.refresh().unwrap();
            let toggle = cx.debug_bounds("project-folder-toggle").unwrap();
            let actions = cx.debug_bounds("project-folder-actions").unwrap();
            assert!(actions.left() >= toggle.right());
            assert!(toggle.contains(&gpui::point(toggle.center().x, actions.center().y)));
            cx.update(|window, app| {
                let panel = window.find("project-folder-papers").bounds();
                for project in [&first, &second] {
                    let child = window.find(project.id.clone()).bounds();
                    assert!(child.left() >= panel.left() + px(16.));
                    assert!(child.top() >= toggle.bottom());
                    assert!(child.right() <= panel.right());
                    assert!(child.bottom() <= panel.bottom());
                }
                let rail = Hsla::from(rgb(Palette::for_theme(app).focus)).opacity(0.55);
                assert!(!window.painted_quads().iter().any(|quad| {
                    quad.border_color == rail
                        && quad.border_widths.left == px(2.).scale(window.scale_factor())
                }));
            });
        }
        let toggle = cx.debug_bounds("project-folder-toggle").unwrap();
        cx.simulate_click(toggle.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| assert!(library.read(app).catalog.expanded_folders.is_empty()));
        let stored = ProjectFolders::read(&projects);
        assert_eq!(stored.names["papers"], "Papers");
        assert_eq!(stored.members[&first.id], "papers");
        assert_eq!(stored.members[&second.id], "papers");

        let actions = cx.debug_bounds("project-folder-actions").unwrap();
        cx.simulate_click(actions.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            assert!(library.read(app).catalog.expanded_folders.is_empty());
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_input("Research");
        cx.simulate_keystrokes("enter");
        assert_eq!(ProjectFolders::read(&projects).names["papers"], "Research");

        cx.refresh().unwrap();
        let actions = cx.debug_bounds("project-folder-actions").unwrap();
        cx.simulate_click(actions.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down down down enter");
        cx.simulate_input("Experiments");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let stored = ProjectFolders::read(&projects);
        let child = stored
            .names
            .iter()
            .find(|(_, name)| *name == "Experiments")
            .unwrap()
            .0
            .clone();
        assert_eq!(stored.parents[&child], "papers");
        cx.update(|_, app| {
            assert!(
                library
                    .read(app)
                    .catalog
                    .expanded_folders
                    .contains("papers")
            );
        });
        cx.refresh().unwrap();
        let parent = cx.update(|window, _| window.find("project-folder-papers").bounds());
        cx.simulate_click(
            parent.origin + point(px(30.), px(16.)),
            gpui::Modifiers::none(),
        );

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.move_project_to_folder(&first.id, None, window, cx));
            });
        });
        cx.refresh().unwrap();
        let actions = cx.debug_bounds("project-folder-actions").unwrap();
        cx.simulate_click(actions.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down down enter");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            window.dispatch_action(
                Box::new(gpui_component::dialog::Confirm { secondary: false }),
                app,
            );
        });
        cx.run_until_parked();
        let stored = ProjectFolders::read(&projects);
        assert_eq!(stored.names.len(), 1);
        assert_eq!(stored.names[&child], "Experiments");
        assert!(stored.parents.is_empty());
        assert!(stored.members.is_empty());
        assert_eq!(list_projects(&projects).unwrap().len(), 2);
    }

    #[test]
    fn project_folders_read_falls_back_when_the_file_is_oversized() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        let path = ProjectFolders::path(&projects);
        std::fs::write(&path, vec![b'x'; (MAX_PROJECT_FOLDERS_BYTES + 1) as usize]).unwrap();
        assert!(ProjectFolders::read(&projects).names.is_empty());
        // A valid object followed by trailing content past the limit is also
        // oversized, not a truncated-but-valid read.
        let mut padded =
            br#"{"names":{"folder-a":"Research"},"members":{},"order":[],"parents":{}}"#.to_vec();
        padded.resize((MAX_PROJECT_FOLDERS_BYTES + 1) as usize, b' ');
        std::fs::write(&path, &padded).unwrap();
        assert!(ProjectFolders::read(&projects).names.is_empty());
        std::fs::write(
            &path,
            r#"{"names":{"folder-a":"Research"},"members":{},"order":[],"parents":{}}"#,
        )
        .unwrap();
        assert_eq!(ProjectFolders::read(&projects).names.len(), 1);
    }
}
