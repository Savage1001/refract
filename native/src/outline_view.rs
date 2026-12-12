use super::{
    Library, Palette,
    async_persistence::AsyncPersistence,
    desktop_scrollbar,
    sidebar_disclosure::{DisclosureFrame, DisclosureTarget, SidebarGeometry, disclosure_chevron},
};
use crate::math_image::{self, MathImage};
use gpui::{
    Context, DragMoveEvent, Entity, EntityId, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Render, RenderImage, ScrollHandle, SharedString, Subscription, Task,
    WeakEntity, Window, div, img, point, prelude::*, px, rgb,
};
use gpui_component::{
    input::{EditorState, RopeExt},
    scroll::ScrollbarAxis,
};
use katex_native::katex::KatexContext;
use refract_native::outline::{TitlePart, sections, title_parts};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const EDIT_DELAY: Duration = Duration::from_millis(75);
const MIN_OUTLINE_HEIGHT: Pixels = px(32.);
const MIN_FILE_TREE_HEIGHT: Pixels = px(48.);
const MATH_FONT_SIZE: f64 = 12.0 * 1.21;

pub(super) struct OutlinePane {
    expanded: bool,
    height: Option<Pixels>,
    preferences: PathBuf,
    /// Serialized background writer for the outline height preference.
    persistence: AsyncPersistence,
    editor: Option<EntityId>,
    rows: Vec<OutlineRow>,
    rows_current: bool,
    request: Option<OutlineRequest>,
    resize: Option<(Pixels, Pixels)>,
    scroll: ScrollHandle,
    toggle_focus: FocusHandle,
    rows_focus: FocusHandle,
    divider_focus: FocusHandle,
    measurement: Rc<Cell<Option<OutlineMeasurement>>>,
    math_context: Arc<OnceLock<Arc<KatexContext>>>,
    retired_images: Arc<Mutex<Vec<Arc<RenderImage>>>>,
    theme_task: Rc<RefCell<Option<Task<()>>>>,
    theme_pending: Rc<Cell<Option<(Theme, u64)>>>,
    theme_generation: Rc<Cell<u64>>,
    /// The Library that owns this pane. Read for slow-changing workspace
    /// state (sidebar geometry, open-file presence, disclosure settle)
    /// and bridged to for discrete cross-pane actions; outline refresh,
    /// resize drags, and row rendering notify only this entity.
    owner: Option<WeakEntity<Library>>,
    /// Disclosure motion frame for the outline, set by the parent Library
    /// render (which owns the sidebar disclosure timeline) each frame.
    pub(super) motion: RefCell<Option<Rc<DisclosureFrame>>>,
    /// Renders of this pane; lets tests prove pane-local notifications.
    pub(super) render_count: usize,
    /// Global theme changes notify this pane directly (its theme
    /// re-rasterization is scheduled from render, so a theme flip must
    /// re-render even when cached siblings skip).
    _theme_subscription: Option<Subscription>,
}

#[derive(Clone, Copy)]
struct OutlineMeasurement {
    geometry: SidebarGeometry,
    height: Pixels,
}

struct OutlineRequest {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for OutlineRequest {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct OutlineRow {
    offset: usize,
    title: String,
    label: Arc<[OutlineLabel]>,
}

enum OutlineLabel {
    Text(SharedString),
    Formula {
        formula: SharedString,
        source: SharedString,
        context: Arc<KatexContext>,
        rendered: Mutex<Option<(Theme, Option<MathImage>)>>,
        retired: Arc<Mutex<Vec<Arc<RenderImage>>>>,
    },
}

impl OutlineLabel {
    /// The rasterization to display right now, in whatever theme it was
    /// rendered. Never rasterizes: KaTeX work must not run synchronously
    /// during render.
    fn cached_image(&self) -> Option<MathImage> {
        let OutlineLabel::Formula { rendered, .. } = self else {
            return None;
        };
        rendered
            .lock()
            .expect("outline formula cache")
            .as_ref()
            .and_then(|(_, image)| image.clone())
    }

    fn cached_theme(&self) -> Option<Theme> {
        let OutlineLabel::Formula { rendered, .. } = self else {
            return None;
        };
        rendered
            .lock()
            .expect("outline formula cache")
            .as_ref()
            .map(|(theme, _)| *theme)
    }

    /// Background contexts only: rasterize for `theme` if the cache holds
    /// another theme, install the result, and queue the superseded image
    /// for `window.drop_image` cleanup.
    fn rasterize_for(&self, theme: Theme) -> Option<MathImage> {
        let OutlineLabel::Formula {
            formula,
            context,
            rendered,
            retired,
            ..
        } = self
        else {
            return None;
        };
        let mut cache = rendered.lock().expect("outline formula cache");
        if let Some((_, image)) = cache.as_ref().filter(|(cached, _)| *cached == theme) {
            return image.clone();
        }
        let image = math_image::render(context, formula, false, MATH_FONT_SIZE, theme.color());
        if let Some((_, Some(previous))) = cache.replace((theme, image.clone())) {
            retired
                .lock()
                .expect("retired outline images")
                .push(previous.image);
        }
        image
    }

    /// Install a rasterization produced on a background worker.
    fn install(&self, theme: Theme, image: Option<MathImage>) {
        let OutlineLabel::Formula {
            rendered, retired, ..
        } = self
        else {
            return;
        };
        let mut cache = rendered.lock().expect("outline formula cache");
        if let Some((_, Some(previous))) = cache.replace((theme, image)) {
            retired
                .lock()
                .expect("retired outline images")
                .push(previous.image);
        }
    }

    fn image(&self) -> Option<Arc<RenderImage>> {
        let OutlineLabel::Formula { rendered, .. } = self else {
            return None;
        };
        rendered
            .lock()
            .expect("outline formula cache")
            .as_ref()
            .and_then(|(_, image)| image.as_ref().map(|image| image.image.clone()))
    }
}

/// The pane's shared KaTeX context, built on first use rather than when
/// the outline pane is created. Outline rasterization runs on background
/// workers, so it shares this one context and drains its own retired
/// queue instead of using `math_image::render_cached`, whose thread-local
/// cache and pending drops only drain on the UI thread that rendered them.
fn shared_math_context(context: &Arc<OnceLock<Arc<KatexContext>>>) -> Arc<KatexContext> {
    context
        .get_or_init(|| Arc::new(KatexContext::default()))
        .clone()
}

/// Rasterize every formula for `theme` on the calling (background) thread.
fn rasterize_formulas(
    formulas: &[SharedString],
    theme: Theme,
    context: &Arc<OnceLock<Arc<KatexContext>>>,
) -> Vec<(SharedString, Option<MathImage>)> {
    let context = shared_math_context(context);
    formulas
        .iter()
        .map(|formula| {
            (
                formula.clone(),
                math_image::render(&context, formula, false, MATH_FONT_SIZE, theme.color()),
            )
        })
        .collect()
}

impl OutlineRow {
    fn images(&self) -> Vec<Arc<RenderImage>> {
        self.label.iter().filter_map(OutlineLabel::image).collect()
    }
}

struct OutlineDrag;

impl Render for OutlineDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

impl OutlinePane {
    pub(super) fn new(
        projects: &Path,
        owner: WeakEntity<Library>,
        persistence: AsyncPersistence,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_subscription =
            cx.observe_global::<gpui_component::Theme>(|_view, cx| cx.notify());
        let preferences = refract_native::profile_path::Profile::from_projects_dir(projects)
            .outline_height_file();
        Self {
            expanded: true,
            height: read_height(&preferences),
            preferences,
            persistence,
            editor: None,
            rows: Vec::new(),
            rows_current: false,
            request: None,
            resize: None,
            scroll: ScrollHandle::new(),
            toggle_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            rows_focus: cx.focus_handle(),
            divider_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            measurement: Rc::default(),
            math_context: Arc::new(OnceLock::new()),
            retired_images: Arc::default(),
            theme_task: Rc::default(),
            theme_pending: Rc::default(),
            theme_generation: Rc::default(),
            owner: Some(owner),
            motion: RefCell::default(),
            render_count: 0,
            _theme_subscription: Some(theme_subscription),
        }
    }

    pub(super) fn clear(&mut self, window: &mut Window) {
        self.request = None;
        self.theme_task.borrow_mut().take();
        self.theme_pending.set(None);
        self.theme_generation
            .set(self.theme_generation.get().wrapping_add(1));
        self.editor = None;
        self.replace_rows(Vec::new(), window);
        self.rows_current = false;
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    /// Formulas whose cached raster is not for `theme`, claiming the next
    /// theme re-render generation. Returns `None` when a re-render is
    /// already pending or every formula is current.
    fn pending_theme_formulas(&self, theme: Theme) -> Option<(u64, Vec<SharedString>)> {
        if self.theme_pending.get().is_some() {
            return None;
        }
        let mut formulas: Vec<SharedString> = Vec::new();
        for part in self.rows.iter().flat_map(|row| row.label.iter()) {
            if let OutlineLabel::Formula { formula, .. } = part
                && part.cached_theme() != Some(theme)
                && !formulas.contains(formula)
            {
                formulas.push(formula.clone());
            }
        }
        if formulas.is_empty() {
            return None;
        }
        let generation = self.theme_generation.get().wrapping_add(1);
        self.theme_generation.set(generation);
        self.theme_pending.set(Some((theme, generation)));
        Some((generation, formulas))
    }

    /// Release every queued superseded texture that no current row still
    /// displays. Runs on theme re-render completion as well as row
    /// replacement, so a bare theme switch cannot accumulate textures.
    fn drain_retired_images(&mut self, window: &mut Window) {
        let current_images: HashSet<_> = self
            .rows
            .iter()
            .flat_map(OutlineRow::images)
            .map(|image| image.id)
            .collect();
        let retired =
            std::mem::take(&mut *self.retired_images.lock().expect("retired outline images"));
        let mut dropped = HashSet::new();
        for image in retired {
            if !current_images.contains(&image.id) && dropped.insert(image.id) {
                let _ = window.drop_image(image);
            }
        }
    }

    pub(super) fn reload_height(&mut self) {
        // A queued background write is newer than the file on disk.
        if self.persistence.is_pending(&self.preferences) {
            return;
        }
        self.height = read_height(&self.preferences);
    }

    fn replace_rows(&mut self, rows: Vec<OutlineRow>, window: &mut Window) {
        self.measurement.set(None);
        let current_images: HashSet<_> = rows
            .iter()
            .flat_map(OutlineRow::images)
            .map(|image| image.id)
            .collect();
        let mut dropped = HashSet::new();
        for image in self.rows.iter().flat_map(OutlineRow::images) {
            if !current_images.contains(&image.id) && dropped.insert(image.id) {
                let _ = window.drop_image(image.clone());
            }
        }
        let retired =
            std::mem::take(&mut *self.retired_images.lock().expect("retired outline images"));
        for image in retired {
            if !current_images.contains(&image.id) && dropped.insert(image.id) {
                let _ = window.drop_image(image);
            }
        }
        self.rows = rows;
    }

    pub(super) fn has_measurement(&self) -> bool {
        self.measurement.get().is_some()
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded = !self.expanded;
        if !self.expanded
            && (self.rows_focus.contains_focused(window, cx)
                || self.divider_focus.is_focused(window))
        {
            window.focus(&self.toggle_focus, cx);
        }
        let expanded = self.expanded;
        let toggle_focus = self.toggle_focus.clone();
        let measurement = self.measurement.get();
        if let Some(owner) = self.owner.clone() {
            // Deferred: toggle can be invoked nested inside a Library
            // update (tests do this), where updating the Library would
            // panic. The disclosure starts at the end of this update
            // cycle, before the next frame draws.
            window.defer(cx, move |window, app| {
                let _ = owner.update(app, |library, cx| {
                    library.start_outline_disclosure(
                        expanded,
                        &toggle_focus,
                        measurement,
                        window,
                        cx,
                    );
                });
            });
        }
        cx.notify();
    }

    fn resize_outline(&mut self, target: Pixels, cx: &mut Context<Self>) {
        let (taken_height, file_tree_height) = self
            .owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, cx| {
                        let taken = library.selection.as_ref().and_then(|selection| {
                            let taken = selection.sidebar_disclosure.take_outline_height();
                            selection.sidebar_disclosure.settle();
                            taken
                        });
                        let file_tree_height = library.file_tree_scroll(cx).bounds.size.height;
                        (taken, file_tree_height)
                    })
                    .ok()
            })
            .unwrap_or((None, px(0.)));
        let visible_height = taken_height.unwrap_or(self.scroll.bounds().size.height);
        if self.rows.is_empty() {
            cx.notify();
            return;
        }
        let content_height = self.scroll.bounds().size.height + self.scroll.max_offset().y;
        let maximum = (visible_height + file_tree_height - MIN_FILE_TREE_HEIGHT)
            .min(content_height)
            .max(MIN_OUTLINE_HEIGHT);
        self.height = Some(target.clamp(MIN_OUTLINE_HEIGHT, maximum));
        cx.notify();
    }

    fn finish_outline_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(height) = self.height {
            // Non-critical preference: persist off the UI thread through
            // the serialized writer (latest-write-wins per path), and
            // surface failures on the owning Library as a toast.
            let path = self.preferences.clone();
            self.persistence.enqueue(
                cx,
                path.clone(),
                "Couldn’t save the outline height.",
                move || write_height(&path, height),
                |_, _| {},
                |outline, cx, message| {
                    if let Some(owner) = outline.owner.clone() {
                        let _ = owner.update(cx, |library, cx| {
                            library.note_persistence_error(message, cx);
                        });
                    } else {
                        eprintln!("{message}");
                    }
                },
            );
            self.sync_height_to_tabs(height, window, cx);
        }
    }

    /// Carry a completed resize to every other tab's pane in memory.
    /// Tabs share one preference file but each pane read it only at
    /// construction, so siblings otherwise keep the height they started
    /// with. The value travels directly instead of being reread from
    /// disk: a sibling's queued save predates this completed resize,
    /// and the shared lane supersedes it or queues this write behind
    /// it, so disk converges to `height` and no read can regress
    /// behind a pending write. Deferred like `toggle`, which can also
    /// run nested inside a Library update.
    fn sync_height_to_tabs(&self, height: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.clone() else {
            return;
        };
        window.defer(cx, move |window, app| {
            let _ = owner.update(app, |library, cx| {
                let Some(tab) = &library.tab else {
                    return;
                };
                tab.defer(window, cx, move |tabs, _, cx| {
                    let views = std::iter::once(tabs.home.clone())
                        .chain(tabs.projects.iter().map(|tab| tab.view.clone()))
                        .collect::<Vec<_>>();
                    for view in views {
                        view.update(cx, |library, cx| {
                            library.outline.update(cx, |pane, cx| {
                                pane.apply_synced_height(height, cx);
                            });
                        });
                    }
                    cx.notify();
                });
            });
        });
    }

    /// Adopt another tab's completed height. A pane mid-drag keeps its
    /// own height: its drag anchor would be disrupted, and completing
    /// that drag rebroadcasts its height to every tab.
    fn apply_synced_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        if self.resize.is_some() || self.height == Some(height) {
            return;
        }
        self.height = Some(height);
        cx.notify();
    }

    /// Schedule background re-rasterization of every formula whose cached
    /// image is for another theme. Called from render; it only records the
    /// request and spawns work, never rasterizes on the render thread.
    /// Rows keep showing their previous-theme images until the worker
    /// finishes, and stale results (theme or file changed meanwhile) are
    /// rejected and their textures released on completion.
    fn schedule_theme_rerender(&self, theme: Theme, window: &Window, cx: &mut Context<Self>) {
        if !self.expanded || !self.rows_current {
            return;
        }
        let Some((generation, formulas)) = self.pending_theme_formulas(theme) else {
            return;
        };
        let editor = self.editor;
        let executor = cx.background_executor().clone();
        let context = self.math_context.clone();
        let task = cx.spawn_in(window, async move |view, cx| {
            let rendered = executor
                .spawn(async move { rasterize_formulas(&formulas, theme, &context) })
                .await;
            let _ = view.update_in(cx, |outline, window, cx| {
                let pending = outline.theme_pending.get();
                outline.theme_pending.set(None);
                let stale = pending != Some((theme, generation))
                    || outline.editor != editor
                    || Theme::from_palette(Palette::for_theme(cx)) != theme;
                if stale {
                    let mut dropped = HashSet::new();
                    for image in rendered.iter().filter_map(|(_, image)| image.as_ref()) {
                        if dropped.insert(image.image.id) {
                            let _ = window.drop_image(image.image.clone());
                        }
                    }
                    outline.drain_retired_images(window);
                    cx.notify();
                    return;
                }
                for row in &mut outline.rows {
                    for part in row.label.iter() {
                        if let OutlineLabel::Formula { formula, .. } = part
                            && part.cached_theme() != Some(theme)
                            && let Some((_, image)) =
                                rendered.iter().find(|(tex, _)| tex == formula)
                        {
                            part.install(theme, image.clone());
                        }
                    }
                }
                outline.drain_retired_images(window);
                cx.notify();
            });
        });
        *self.theme_task.borrow_mut() = Some(task);
    }
}

impl Library {
    pub(super) fn refresh_outline(
        &mut self,
        editor: &Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_editor().as_ref() != Some(editor) {
            return;
        }
        let id = editor.entity_id();
        let outline = self.outline.clone();
        let changed_file = outline.read(cx).editor != Some(id);
        let executor = cx.background_executor().clone();
        let math_context = outline.read(cx).math_context.clone();
        let retired_images = outline.read(cx).retired_images.clone();
        let owner = outline.read(cx).owner.clone();
        let editor = editor.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = cancel.clone();
        // The refresh debounce and row replacement run on the outline
        // entity, so a completed refresh re-renders only the outline.
        outline.update(cx, |outline, cx| {
            if changed_file {
                outline.clear(window);
                outline.editor = Some(id);
            }
            outline.request = None;
            outline.rows_current = false;
            let task = cx.spawn_in(window, async move |view, cx| {
                if !changed_file {
                    executor.timer(EDIT_DELAY).await;
                }
                if worker.load(Ordering::Relaxed) {
                    return;
                }
                // Read the editor buffer and existing titles only once the
                // debounce has elapsed, so rapid typing never copies them.
                let snapshot = owner.as_ref().and_then(|owner| {
                    owner
                        .update_in(cx, |library, _window, cx| {
                            if library.outline.read(cx).editor != Some(id)
                                || library.active_editor().as_ref() != Some(&editor)
                            {
                                return None;
                            }
                            let source = editor.read(cx).value();
                            let existing: HashMap<String, Arc<[OutlineLabel]>> = library
                                .outline
                                .read(cx)
                                .rows
                                .iter()
                                .map(|row| (row.title.clone(), row.label.clone()))
                                .collect();
                            let theme = Theme::from_palette(Palette::for_theme(cx));
                            Some((source, existing, theme))
                        })
                        .ok()
                        .flatten()
                });
                let Some((source, existing, theme)) = snapshot else {
                    return;
                };
                let rows = executor
                    .spawn(async move {
                        outline_rows(
                            source.as_ref(),
                            existing,
                            theme,
                            math_context,
                            retired_images,
                            &worker,
                        )
                    })
                    .await;
                let _ = view.update_in(cx, |outline, window, cx| {
                    if outline.editor == Some(id) {
                        outline.replace_rows(rows, window);
                        outline.rows_current = true;
                        cx.notify();
                    }
                });
            });
            outline.request = Some(OutlineRequest {
                cancel,
                _task: task,
            });
        });
    }

    /// Start (or settle) the sidebar disclosure animation for an outline
    /// toggle. Discrete: bridges from the outline entity's toggle.
    fn start_outline_disclosure(
        &mut self,
        expanded: bool,
        toggle_focus: &FocusHandle,
        measurement: Option<OutlineMeasurement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &self.selection {
            let sidebar = self
                .workspace_layout
                .sidebar_width(f32::from(window.viewport_size().width));
            let geometry = SidebarGeometry::new(window, sidebar);
            if let Some(measurement) = measurement.filter(|m| m.geometry == geometry) {
                selection.sidebar_disclosure.start(
                    DisclosureTarget::Outline,
                    toggle_focus,
                    geometry,
                    measurement.height,
                    expanded,
                    window,
                    cx,
                );
            } else {
                selection.sidebar_disclosure.settle();
            }
        }
        if let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
        cx.notify();
    }

    /// Jump the editor (and PDF, when visible) to an outline offset the
    /// pane already resolved. The pane resolves the offset because this
    /// runs nested inside the pane's own update.
    fn select_outline_offset(
        &mut self,
        editor: Entity<EditorState>,
        offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reveal_workspace_pane(refract_native::workspace_layout::Pane::Editor, window, cx);
        let position = editor.read(cx).text().offset_to_position(offset);
        editor.update(cx, |editor, cx| {
            editor.unfold_at(position, cx);
            editor.set_selected_range(offset..offset, cx);
        });
        if self.pdf_is_visible(window)
            && self
                .selection
                .as_ref()
                .is_some_and(|selection| selection.build.pdf().is_some())
        {
            self.show_source_in_pdf(window, cx);
        }
    }
}

impl Render for OutlinePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;
        let palette = Palette::for_theme(cx);
        let (geometry, file_some) = self
            .owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| {
                        let width = f32::from(window.viewport_size().width);
                        let sidebar = library.workspace_layout.sidebar_width(width);
                        let file_some = library
                            .selection
                            .as_ref()
                            .is_some_and(|selection| selection.file.is_some());
                        (SidebarGeometry::new(window, sidebar), file_some)
                    })
                    .ok()
            })
            .unwrap_or_else(|| (SidebarGeometry::new(window, 0.), false));
        let expanded = self.expanded;
        let motion = self
            .motion
            .borrow()
            .clone()
            .filter(|frame| frame.target == DisclosureTarget::Outline);
        let mode = Theme::from_palette(palette);
        self.schedule_theme_rerender(mode, window, cx);
        div()
            .id("outline")
            .relative()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .when(!expanded, |panel| {
                panel.border_t_1().border_color(rgb(palette.border))
            })
            .mt_2()
            .pt(if expanded { px(9.) } else { px(8.) })
            .text_color(rgb(palette.sidebar_muted))
            .text_size(px(12.))
            .line_height(px(18.))
            .child(
                div()
                    .id("outline-toggle")
                    .debug_selector(|| "outline-toggle".into())
                    .role(gpui::Role::Button)
                    .aria_label("Outline")
                    .aria_expanded(expanded)
                    .track_focus(&self.toggle_focus)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .h(px(32.))
                    .px(px(11.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .font_weight(FontWeight::SEMIBOLD)
                    .hover(move |style| style.bg(rgb(palette.selection)))
                    .focus(move |style| style.bg(rgb(palette.selection)))
                    .child(
                        disclosure_chevron(expanded, motion.as_deref())
                            .size(px(14.))
                            .text_color(rgb(palette.sidebar_muted)),
                    )
                    .child(crate::tracked_label::tracked_label("OUTLINE", 0.05))
                    .on_click(cx.listener(|pane, _, window, cx| pane.toggle(window, cx))),
            )
            .when(expanded, |panel| panel.child(self.divider(palette, cx)))
            .when(expanded || motion.is_some(), |panel| {
                let scroll = self.scroll.clone();
                let measurement = self.measurement.clone();
                let list = div()
                    .when(motion.is_none(), |list| {
                        list.on_children_prepainted(move |_, _, _| {
                            measurement.set(Some(OutlineMeasurement {
                                geometry,
                                height: scroll.bounds().size.height,
                            }));
                        })
                    })
                    .id("outline-list")
                    .debug_selector(|| "outline-list".into())
                    .track_scroll(&self.scroll)
                    .min_h(px(0.))
                    .on_scroll(cx.listener(|pane, _, _, cx| {
                        if let Some(owner) = pane.owner.clone() {
                            let _ = owner.update(cx, |library, cx| {
                                if library.settle_sidebar_disclosure(cx) {
                                    cx.notify();
                                }
                            });
                        }
                    }))
                    .when(expanded, |list| {
                        list.track_focus(&self.rows_focus).overflow_y_scroll()
                    })
                    .when(!expanded, |list| list.overflow_hidden())
                    .when_some(motion.as_ref().map(|frame| frame.extent), |list, height| {
                        list.h(height)
                    })
                    .when(motion.is_none(), |list| {
                        list.when_some(self.height, |list, height| list.max_h(height))
                    })
                    .when(file_some, |list| {
                        list.children(
                            self.rows
                                .iter()
                                .enumerate()
                                .map(|(index, row)| outline_row(row, index, palette, expanded, cx)),
                        )
                        .when(!self.rows.is_empty(), |list| {
                            list.child(div().h(px(8.)).flex_none())
                        })
                    });
                if let Some(motion) = motion {
                    panel.child(
                        div()
                            .flex_none()
                            .h(motion.height)
                            .min_h(px(0.))
                            .overflow_hidden()
                            .child(list),
                    )
                } else {
                    panel.child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .min_h(px(0.))
                            .child(list)
                            .child(
                                desktop_scrollbar(&self.scroll, palette)
                                    .axis(ScrollbarAxis::Vertical),
                            ),
                    )
                }
            })
    }
}

impl OutlinePane {
    fn divider(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("outline-resize")
            .debug_selector(|| "outline-resize".into())
            .absolute()
            .top(px(-8.))
            .left_0()
            .right_0()
            .h(px(9.))
            .track_focus(&self.divider_focus)
            .cursor_row_resize()
            .border_b_1()
            .border_color(rgb(palette.border))
            .hover(move |style| style.border_color(rgb(palette.focus)))
            .focus(move |style| style.border_color(rgb(palette.focus)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|pane, event: &MouseDownEvent, _, _| {
                    pane.resize = Some((event.position.y, pane.scroll.bounds().size.height));
                }),
            )
            .on_drag(OutlineDrag, |_, _, _, cx| cx.new(|_| OutlineDrag))
            .on_drag_move(
                cx.listener(|pane, event: &DragMoveEvent<OutlineDrag>, _, cx| {
                    if let Some((y, height)) = pane.resize {
                        pane.resize_outline(height + y - event.event.position.y, cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|pane, _, window, cx| {
                    if pane.resize.take().is_some() {
                        pane.finish_outline_resize(window, cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|pane, _, window, cx| {
                    if pane.resize.take().is_some() {
                        pane.finish_outline_resize(window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|pane, event: &KeyDownEvent, window, cx| {
                let delta = match event.keystroke.key.as_str() {
                    "up" => px(10.),
                    "down" => px(-10.),
                    _ => return,
                };
                let height = pane.scroll.bounds().size.height;
                pane.resize_outline(height + delta, cx);
                pane.finish_outline_resize(window, cx);
                cx.stop_propagation();
            }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Theme {
    Light,
    Dark,
}

impl Theme {
    fn from_palette(palette: Palette) -> Self {
        if palette.canvas == 0x0a0a0a {
            Self::Dark
        } else {
            Self::Light
        }
    }

    fn color(self) -> u32 {
        match self {
            Theme::Light => 0x71717b,
            Theme::Dark => 0xa3a3a3,
        }
    }
}

fn outline_row(
    row: &OutlineRow,
    index: usize,
    palette: Palette,
    interactive: bool,
    cx: &Context<OutlinePane>,
) -> impl IntoElement {
    div()
        .id(("outline-row", index))
        .debug_selector(|| format!("outline-row-{index}"))
        .w_full()
        .flex_none()
        .rounded(px(6.))
        .border_1()
        .border_color(gpui::transparent_black())
        .px(px(20.))
        .py(px(6.))
        .flex()
        .flex_wrap()
        .items_baseline()
        .when(interactive, |row_element| {
            row_element
                .role(gpui::Role::Button)
                .aria_label(row.title.clone())
                .tab_index(1)
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(palette.selection)))
                .focus(move |style| style.bg(rgb(palette.selection)))
                .on_click(cx.listener(move |pane, _, window, cx| {
                    let Some(owner) = pane.owner.clone() else {
                        return;
                    };
                    let Some(editor) = owner
                        .read_with(cx, |library, _| library.active_editor())
                        .ok()
                        .flatten()
                    else {
                        return;
                    };
                    if pane.editor != Some(editor.entity_id()) {
                        return;
                    }
                    let offset = if pane.rows_current {
                        pane.rows.get(index).map(|row| row.offset)
                    } else {
                        // A heading can move while the latest edit is waiting
                        // for the outline refresh.
                        let source = editor.read(cx).value();
                        sections(source.as_ref())
                            .get(index)
                            .map(|section| section.offset)
                    };
                    let Some(offset) = offset else {
                        return;
                    };
                    let _ = owner.update(cx, |library, cx| {
                        library.select_outline_offset(editor, offset, window, cx);
                    });
                }))
        })
        .children(row.label.iter().map(|part| {
            match part {
                OutlineLabel::Text(text) => div()
                    .min_w(px(0.))
                    .whitespace_normal()
                    .child(text.clone())
                    .into_any_element(),
                OutlineLabel::Formula { source, .. } => match part.cached_image() {
                    Some(image) => img(image.image.clone())
                        .w(image.width)
                        .h(image.height)
                        .relative()
                        .top(image.depth)
                        .into_any_element(),
                    None => div()
                        .min_w(px(0.))
                        .whitespace_normal()
                        .child(source.clone())
                        .into_any_element(),
                },
            }
        }))
}

fn outline_rows(
    source: &str,
    mut existing: HashMap<String, Arc<[OutlineLabel]>>,
    theme: Theme,
    context: Arc<OnceLock<Arc<KatexContext>>>,
    retired: Arc<Mutex<Vec<Arc<RenderImage>>>>,
    cancel: &AtomicBool,
) -> Vec<OutlineRow> {
    use std::collections::hash_map::Entry;

    sections(source)
        .into_iter()
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .map(|section| {
            let label = match existing.entry(section.title.to_owned()) {
                Entry::Vacant(entry) => {
                    let built = outline_label(section.title, theme, &context, &retired);
                    entry.insert(built.clone());
                    built
                }
                Entry::Occupied(entry) => {
                    // Re-rasterize on this worker if the cached formula was
                    // rendered for the other theme.
                    for part in entry.get().iter() {
                        let _ = part.rasterize_for(theme);
                    }
                    entry.get().clone()
                }
            };
            OutlineRow {
                offset: section.offset,
                title: section.title.to_owned(),
                label,
            }
        })
        .collect()
}

fn outline_label(
    title: &str,
    theme: Theme,
    context: &Arc<OnceLock<Arc<KatexContext>>>,
    retired: &Arc<Mutex<Vec<Arc<RenderImage>>>>,
) -> Arc<[OutlineLabel]> {
    title_parts(title)
        .into_iter()
        .map(|part| match part {
            TitlePart::Text(text) => OutlineLabel::Text(text.to_owned().into()),
            TitlePart::Math { formula, source } => {
                let context = shared_math_context(context);
                match render_formula(&context, formula, theme) {
                    Some(image) => OutlineLabel::Formula {
                        formula: formula.to_owned().into(),
                        source: source.to_owned().into(),
                        context,
                        rendered: Mutex::new(Some((theme, Some(image)))),
                        retired: retired.clone(),
                    },
                    None => OutlineLabel::Text(source.to_owned().into()),
                }
            }
        })
        .collect::<Vec<_>>()
        .into()
}

fn render_formula(context: &KatexContext, formula: &str, theme: Theme) -> Option<MathImage> {
    math_image::render(context, formula, false, MATH_FONT_SIZE, theme.color())
}

fn read_height(path: &Path) -> Option<Pixels> {
    let mut value = String::new();
    File::open(path)
        .ok()?
        .take(64)
        .read_to_string(&mut value)
        .ok()?;
    let height = value.trim().parse::<f32>().ok()?;
    (height.is_finite() && height >= f32::from(MIN_OUTLINE_HEIGHT)).then(|| px(height))
}

fn write_height(path: &Path, height: Pixels) -> std::io::Result<()> {
    // Outline height is a non-critical UI preference: atomic temp-file +
    // persist rename, without `fsync`.
    let directory = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut stage = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(stage, "{}", f32::from(height))?;
    stage.flush()?;
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app, workspace_motion::LAYOUT_DURATION};
    use gpui::{Modifiers, TestAppContext, size};
    use gpui_component::input::Position;
    use refract_native::create_project;

    #[gpui::test]
    fn outline_renders_math_and_follows_new_headings(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let source =
            "\\section{Introduction}\n🙂 \\subsection*{$J_{2}$ Truth, \\(\\Delta t=1800\\) s}\n";
        fs::write(projects.join(&project.id).join("main.tex"), source).unwrap();
        cx.update(initialize_app);
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let library = cx.new(|cx| Library::new(projects, window, cx));
            view = Some(library.clone());
            Root::new(library, window, cx)
        });
        let library = view.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let rows = &library.read(app).outline.read(app).rows;
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows[1]
                    .label
                    .iter()
                    .filter(|part| matches!(part, OutlineLabel::Formula { .. }))
                    .count(),
                2
            );
        });
        let row = cx.debug_bounds("outline-row-1").unwrap();
        cx.simulate_click(row.center(), Modifiers::none());
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            assert_eq!(editor.read(app).cursor_position(), Position::new(1, 2));
            editor.update(app, |editor, cx| {
                let end = source.encode_utf16().count();
                gpui::EntityInputHandler::replace_text_in_range(
                    editor,
                    Some(end..end),
                    "\\section{Conclusion}\n",
                    window,
                    cx,
                );
            });
        });
        cx.executor().advance_clock(EDIT_DELAY);
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("outline-row-2").is_some());
        let divider = cx.debug_bounds("outline-resize").unwrap().center();
        let initial = cx.debug_bounds("outline-list").unwrap().size.height;
        let above = point(divider.x, divider.y - px(100.));
        cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            point(divider.x, divider.y - px(20.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(above, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(above, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("outline-list").unwrap().size.height,
            initial
        );
    }

    #[gpui::test]
    fn outline_math_rerenders_in_the_active_theme_after_a_theme_switch(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let source = "\\section{Introduction}\n\\subsection*{$J_{2}$ Truth}\n";
        fs::write(projects.join(&project.id).join("main.tex"), source).unwrap();
        cx.update(initialize_app);
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let library = cx.new(|cx| Library::new(projects.clone(), window, cx));
            view = Some(library.clone());
            Root::new(library, window, cx)
        });
        let library = view.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let (initial_theme, initial_images) = cx.update(|_, app| {
            let theme = Theme::from_palette(Palette::for_theme(app));
            let images = library
                .read(app)
                .outline
                .read(app)
                .rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            (theme, images)
        });
        assert!(!initial_images.is_empty());
        let (other_theme, other_mode, initial_mode) = match initial_theme {
            Theme::Light => (
                Theme::Dark,
                gpui_component::ThemeMode::Dark,
                gpui_component::ThemeMode::Light,
            ),
            Theme::Dark => (
                Theme::Light,
                gpui_component::ThemeMode::Light,
                gpui_component::ThemeMode::Dark,
            ),
        };
        cx.update(|_, app| gpui_component::Theme::change(other_mode, None, app));
        cx.refresh().unwrap();
        // Rendering records the mismatch and schedules background work; it
        // must not rasterize synchronously, so the previous theme's images
        // are still the ones displayed.
        cx.update(|_, app| {
            let outline = library.read(app).outline.read(app);
            let images = outline
                .rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            assert_eq!(images, initial_images);
            for part in outline.rows[1].label.iter() {
                if let OutlineLabel::Formula { .. } = part {
                    assert_eq!(part.cached_theme(), Some(initial_theme));
                }
            }
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let other_images = cx.update(|_, app| {
            let outline = library.read(app).outline.read(app);
            let images = outline
                .rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            assert_ne!(images, initial_images);
            for part in outline.rows[1].label.iter() {
                if let OutlineLabel::Formula { .. } = part {
                    assert_eq!(part.cached_theme(), Some(other_theme));
                }
            }
            assert!(outline.retired_images.lock().unwrap().is_empty());
            images
        });
        // Toggle away and back while a re-render is pending: the pending
        // result targets the intermediate theme and must be rejected, not
        // installed over the now-current theme's images.
        cx.update(|_, app| gpui_component::Theme::change(initial_mode, None, app));
        cx.refresh().unwrap();
        cx.update(|_, app| gpui_component::Theme::change(other_mode, None, app));
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let outline = library.read(app).outline.read(app);
            let images = outline
                .rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            assert_eq!(images, other_images);
            for part in outline.rows[1].label.iter() {
                if let OutlineLabel::Formula { .. } = part {
                    assert_eq!(part.cached_theme(), Some(other_theme));
                }
            }
            assert!(outline.retired_images.lock().unwrap().is_empty());
        });
        // A final toggle completes cleanly and drains its superseded images
        // on completion, with no file edit involved.
        cx.update(|_, app| gpui_component::Theme::change(initial_mode, None, app));
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let outline = library.read(app).outline.read(app);
            let images = outline
                .rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            assert_ne!(images, other_images);
            for part in outline.rows[1].label.iter() {
                if let OutlineLabel::Formula { .. } = part {
                    assert_eq!(part.cached_theme(), Some(initial_theme));
                }
            }
            assert!(outline.retired_images.lock().unwrap().is_empty());
        });
    }

    #[gpui::test]
    fn outline_divider_resizes_and_remembers_its_height(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let source = (1..=40)
            .map(|index| format!("\\section{{Section {index}}}\n"))
            .collect::<String>();
        fs::write(projects.join(&project.id).join("main.tex"), source).unwrap();
        cx.update(initialize_app);
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let library = cx.new(|cx| Library::new(projects.clone(), window, cx));
            view = Some(library.clone());
            Root::new(library, window, cx)
        });
        let library = view.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let divider = cx.debug_bounds("outline-resize").unwrap().center();
        let initial = cx.debug_bounds("outline-list").unwrap().size.height;
        let down = |offset| point(divider.x, divider.y + px(offset));
        cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(down(20.), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(down(100.), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(down(100.), MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let shorter = cx.debug_bounds("outline-list").unwrap().size.height;
        assert!(shorter <= initial - px(90.));
        assert_eq!(
            read_height(
                &refract_native::profile_path::Profile::from_projects_dir(&projects)
                    .outline_height_file()
            ),
            Some(shorter)
        );
        let divider = cx.debug_bounds("outline-resize").unwrap().center();
        cx.simulate_click(divider, Modifiers::none());
        cx.simulate_keystrokes("up");
        cx.refresh().unwrap();
        let taller = cx.debug_bounds("outline-list").unwrap().size.height;
        assert_eq!(taller, shorter + px(10.));
        let opened = cx.debug_bounds("outline-toggle").unwrap();
        let workspace = cx.debug_bounds("workspace-resize").unwrap();
        let row = cx.debug_bounds("outline-row-1").unwrap();
        cx.simulate_click(row.center(), Modifiers::none());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(
                    view.outline
                        .read(cx)
                        .rows_focus
                        .contains_focused(window, cx)
                );
                view.outline
                    .update(cx, |outline, cx| outline.toggle(window, cx));
                assert!(view.outline.read(cx).toggle_focus.is_focused(window));
            });
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("outline-toggle").unwrap(), opened);
        cx.update(|window, app| {
            let outline = library.read(app).outline.read(app);
            assert!(!outline.expanded);
            assert!(
                library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .sidebar_disclosure
                    .is_animating()
            );
            let nodes = gpui::base::test_support::snapshots(window);
            assert!(!nodes.iter().any(|node| node.label() == Some("Section 2")));
        });

        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let midpoint = cx.debug_bounds("outline-toggle").unwrap();
        assert!(
            midpoint.top() > opened.top(),
            "outline top stayed at {midpoint:?} from {opened:?}"
        );
        assert_eq!(cx.debug_bounds("workspace-resize").unwrap(), workspace);

        cx.simulate_mouse_down(midpoint.center(), MouseButton::Left, Modifiers::none());
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("outline-toggle").unwrap(), midpoint);
        cx.simulate_mouse_up(midpoint.center(), MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let reversed = cx.debug_bounds("outline-toggle").unwrap();
        assert!((reversed.top() - midpoint.top()).abs() <= px(1.));
        cx.update(|_, app| {
            assert!(library.read(app).outline.read(app).expanded);
            app.set_reduce_motion(true);
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("outline-list").unwrap().size.height, taller);
        assert_eq!(cx.debug_bounds("outline-toggle").unwrap(), opened);
        cx.simulate_click(opened.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("outline-list").is_none());
    }

    #[gpui::test]
    fn outline_height_syncs_to_other_tabs_without_disrupting_a_drag(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let first = create_project(&projects, "First").unwrap();
        let second = create_project(&projects, "Second").unwrap();
        let source = (1..=40)
            .map(|index| format!("\\section{{Section {index}}}\n"))
            .collect::<String>();
        for project in [&first, &second] {
            fs::write(projects.join(&project.id).join("main.tex"), &source).unwrap();
        }
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut tabs_view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view =
                cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
            crate::project_tabs::ProjectTabs::guard_window_close(&view, window, cx);
            tabs_view = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        let tabs = tabs_view.unwrap();
        for project in [first.clone(), second.clone()] {
            cx.update(|window, app| {
                tabs.update(app, |tabs, cx| {
                    tabs.attach_project(project, false, true, window, cx);
                });
            });
            cx.run_until_parked();
        }
        cx.refresh().unwrap();
        let (home_pane, first_pane, second_pane) = cx.update(|_, app| {
            let tabs = tabs.read(app);
            let pane = |id: &str| {
                tabs.projects
                    .iter()
                    .find(|tab| tab.id == id)
                    .unwrap()
                    .view
                    .read(app)
                    .outline
                    .clone()
            };
            (
                tabs.home.read(app).outline.clone(),
                pane(&first.id),
                pane(&second.id),
            )
        });
        // A completed resize reaches every tab, including Home, which
        // previously kept the height read at construction.
        cx.update(|_, app| {
            first_pane.update(app, |pane, _| pane.height = Some(px(120.)));
            second_pane.update(app, |pane, _| pane.height = Some(px(200.)));
            home_pane.update(app, |pane, _| pane.height = Some(px(90.)));
        });
        cx.update(|window, app| {
            first_pane.update(app, |pane, cx| pane.finish_outline_resize(window, cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(second_pane.read(app).height, Some(px(120.)));
            assert_eq!(home_pane.read(app).height, Some(px(120.)));
        });
        // A pane mid-drag is not overwritten; its own completion will
        // rebroadcast when it finishes.
        cx.update(|_, app| {
            first_pane.update(app, |pane, _| pane.height = Some(px(150.)));
            second_pane.update(app, |pane, _| {
                pane.height = Some(px(200.));
                pane.resize = Some((px(0.), px(200.)));
            });
        });
        cx.update(|window, app| {
            first_pane.update(app, |pane, cx| pane.finish_outline_resize(window, cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let second = second_pane.read(app);
            assert_eq!(second.height, Some(px(200.)));
            assert!(second.resize.is_some());
        });
        // Pending saves keep completion order: the sibling's queued
        // save lands first, then the later completed resize replaces
        // it on disk and in every tab.
        cx.update(|_, app| {
            second_pane.update(app, |pane, _| {
                pane.resize = None;
                pane.height = Some(px(180.));
            });
        });
        cx.update(|window, app| {
            second_pane.update(app, |pane, cx| pane.finish_outline_resize(window, cx));
        });
        cx.update(|_, app| {
            first_pane.update(app, |pane, _| pane.height = Some(px(160.)));
        });
        cx.update(|window, app| {
            first_pane.update(app, |pane, cx| pane.finish_outline_resize(window, cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(first_pane.read(app).height, Some(px(160.)));
            assert_eq!(second_pane.read(app).height, Some(px(160.)));
            assert_eq!(home_pane.read(app).height, Some(px(160.)));
        });
        assert_eq!(
            read_height(
                &refract_native::profile_path::Profile::from_projects_dir(&projects)
                    .outline_height_file()
            ),
            Some(px(160.))
        );
    }
}
