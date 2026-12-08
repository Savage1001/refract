use super::{
    Library, Palette, Selection, desktop_scrollbar,
    sidebar_disclosure::{DisclosureFrame, DisclosureTarget, SidebarGeometry, disclosure_chevron},
};
use crate::math_image::{self, MathImage};
use gpui::{
    App, Context, DragMoveEvent, Entity, EntityId, FocusHandle, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Render, RenderImage, ScrollHandle, SharedString, Task,
    Window, div, img, point, prelude::*, px, rgb,
};
use gpui_component::{
    input::{EditorState, RopeExt},
    scroll::ScrollbarAxis,
};
use katex_native::katex::KatexContext;
use refract_native::outline::{TitlePart, sections, title_parts};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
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
    pub(super) file_scroll: ScrollHandle,
    math_context: Arc<KatexContext>,
    retired_images: Arc<Mutex<Vec<Arc<RenderImage>>>>,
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
    /// The formula rasterized for `theme`, rasterizing it on first use in
    /// that theme. Only the active theme is ever rendered; a theme switch
    /// re-renders lazily here and queues the superseded image for the next
    /// `replace_rows` cleanup.
    fn formula_image(&self, theme: Theme) -> Option<MathImage> {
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
    pub(super) fn new(projects: &Path, cx: &App) -> Self {
        let preferences = refract_native::profile_path::Profile::from_projects_dir(projects)
            .outline_height_file();
        Self {
            expanded: true,
            height: read_height(&preferences),
            preferences,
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
            file_scroll: ScrollHandle::new(),
            math_context: Arc::new(KatexContext::default()),
            retired_images: Arc::default(),
        }
    }

    pub(super) fn clear(&mut self, window: &mut Window) {
        self.request = None;
        self.editor = None;
        self.replace_rows(Vec::new(), window);
        self.rows_current = false;
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    pub(super) fn reload_height(&mut self) {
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
        let changed_file = self.outline.editor != Some(id);
        if changed_file {
            self.outline.clear(window);
            self.outline.editor = Some(id);
        }
        self.outline.request = None;
        self.outline.rows_current = false;
        let editor = editor.clone();
        let executor = cx.background_executor().clone();
        let math_context = self.outline.math_context.clone();
        let retired_images = self.outline.retired_images.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = cancel.clone();
        let task = cx.spawn_in(window, async move |library, cx| {
            if !changed_file {
                executor.timer(EDIT_DELAY).await;
            }
            if worker.load(Ordering::Relaxed) {
                return;
            }
            // Read the editor buffer and existing titles only once the
            // debounce has elapsed, so rapid typing never copies them.
            let snapshot = library.update_in(cx, |library, _, cx| {
                if library.outline.editor != Some(id)
                    || library.active_editor().as_ref() != Some(&editor)
                {
                    return None;
                }
                let source = editor.read(cx).value();
                let existing: HashMap<String, Arc<[OutlineLabel]>> = library
                    .outline
                    .rows
                    .iter()
                    .map(|row| (row.title.clone(), row.label.clone()))
                    .collect();
                let theme = Theme::from_palette(Palette::for_theme(cx));
                Some((source, existing, theme))
            });
            let Ok(Some((source, existing, theme))) = snapshot else {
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
            let _ = library.update_in(cx, |library, window, cx| {
                if library.outline.editor == Some(id) {
                    library.outline.replace_rows(rows, window);
                    library.outline.rows_current = true;
                    cx.notify();
                }
            });
        });
        self.outline.request = Some(OutlineRequest {
            cancel,
            _task: task,
        });
    }

    fn select_outline_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        if self.outline.editor != Some(editor.entity_id()) {
            return;
        }
        let offset = if self.outline.rows_current {
            self.outline.rows.get(index).map(|row| row.offset)
        } else {
            // A heading can move while the latest edit is waiting for the outline refresh.
            let source = editor.read(cx).value();
            sections(source.as_ref())
                .get(index)
                .map(|section| section.offset)
        };
        let Some(offset) = offset else {
            return;
        };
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

    fn resize_outline(&mut self, target: Pixels, cx: &mut Context<Self>) {
        let outline = &mut self.outline;
        let visible_height = self
            .selection
            .as_ref()
            .and_then(|selection| selection.sidebar_disclosure.take_outline_height())
            .unwrap_or(outline.scroll.bounds().size.height);
        if let Some(selection) = &self.selection {
            selection.sidebar_disclosure.settle();
        }
        if outline.rows.is_empty() {
            cx.notify();
            return;
        }
        let content_height = outline.scroll.bounds().size.height + outline.scroll.max_offset().y;
        let maximum = (visible_height + outline.file_scroll.bounds().size.height
            - MIN_FILE_TREE_HEIGHT)
            .min(content_height)
            .max(MIN_OUTLINE_HEIGHT);
        outline.height = Some(target.clamp(MIN_OUTLINE_HEIGHT, maximum));
        cx.notify();
    }

    fn finish_outline_resize(&mut self) {
        if let Some(height) = self.outline.height
            && let Err(error) = write_height(&self.outline.preferences, height)
        {
            eprintln!("Couldn’t save the outline height: {error}");
        }
    }

    fn toggle_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let outline = &mut self.outline;
        outline.expanded = !outline.expanded;
        if !outline.expanded
            && (outline.rows_focus.contains_focused(window, cx)
                || outline.divider_focus.is_focused(window))
        {
            window.focus(&outline.toggle_focus, cx);
        }
        if let Some(selection) = &self.selection {
            let sidebar = self
                .workspace_layout
                .sidebar_width(f32::from(window.viewport_size().width));
            let geometry = SidebarGeometry::new(window, sidebar);
            if let Some(measurement) = outline.measurement.get().filter(|m| m.geometry == geometry)
            {
                selection.sidebar_disclosure.start(
                    DisclosureTarget::Outline,
                    &outline.toggle_focus,
                    geometry,
                    measurement.height,
                    outline.expanded,
                    window,
                    cx,
                );
            } else {
                selection.sidebar_disclosure.settle();
            }
        }
        cx.notify();
    }

    pub(super) fn outline_pane(
        &self,
        selection: &Selection,
        geometry: SidebarGeometry,
        motion: Option<&DisclosureFrame>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let outline = &self.outline;
        let expanded = outline.expanded;
        let motion = motion.filter(|frame| frame.target == DisclosureTarget::Outline);
        let mode = Theme::from_palette(palette);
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
                    .track_focus(&outline.toggle_focus)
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
                        disclosure_chevron(expanded, motion)
                            .size(px(14.))
                            .text_color(rgb(palette.sidebar_muted)),
                    )
                    .child(crate::tracked_label::tracked_label("OUTLINE", 0.05))
                    .on_click(cx.listener(|view, _, window, cx| view.toggle_outline(window, cx))),
            )
            .when(expanded, |panel| {
                panel.child(self.outline_divider(palette, cx))
            })
            .when(expanded || motion.is_some(), |panel| {
                let scroll = outline.scroll.clone();
                let measurement = outline.measurement.clone();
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
                    .track_scroll(&outline.scroll)
                    .min_h(px(0.))
                    .on_scroll(cx.listener(|view, _, _, cx| {
                        if view.settle_sidebar_disclosure() {
                            cx.notify();
                        }
                    }))
                    .when(expanded, |list| {
                        list.track_focus(&outline.rows_focus).overflow_y_scroll()
                    })
                    .when(!expanded, |list| list.overflow_hidden())
                    .when_some(motion.map(|frame| frame.extent), |list, height| {
                        list.h(height)
                    })
                    .when(motion.is_none(), |list| {
                        list.when_some(outline.height, |list, height| list.max_h(height))
                    })
                    .when(selection.file.is_some(), |list| {
                        list.children(outline.rows.iter().enumerate().map(|(index, row)| {
                            outline_row(row, index, mode, palette, expanded, cx)
                        }))
                        .when(!outline.rows.is_empty(), |list| {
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
                                desktop_scrollbar(&outline.scroll, palette)
                                    .axis(ScrollbarAxis::Vertical),
                            ),
                    )
                }
            })
    }

    fn outline_divider(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("outline-resize")
            .debug_selector(|| "outline-resize".into())
            .absolute()
            .top(px(-8.))
            .left_0()
            .right_0()
            .h(px(9.))
            .track_focus(&self.outline.divider_focus)
            .cursor_row_resize()
            .border_b_1()
            .border_color(rgb(palette.border))
            .hover(move |style| style.border_color(rgb(palette.focus)))
            .focus(move |style| style.border_color(rgb(palette.focus)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event: &MouseDownEvent, _, _| {
                    view.outline.resize =
                        Some((event.position.y, view.outline.scroll.bounds().size.height));
                }),
            )
            .on_drag(OutlineDrag, |_, _, _, cx| cx.new(|_| OutlineDrag))
            .on_drag_move(
                cx.listener(|view, event: &DragMoveEvent<OutlineDrag>, _, cx| {
                    if let Some((y, height)) = view.outline.resize {
                        view.resize_outline(height + y - event.event.position.y, cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, _| {
                    if view.outline.resize.take().is_some() {
                        view.finish_outline_resize();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, _| {
                    if view.outline.resize.take().is_some() {
                        view.finish_outline_resize();
                    }
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, _, cx| {
                let delta = match event.keystroke.key.as_str() {
                    "up" => px(10.),
                    "down" => px(-10.),
                    _ => return,
                };
                let height = view.outline.scroll.bounds().size.height;
                view.resize_outline(height + delta, cx);
                view.finish_outline_resize();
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
    theme: Theme,
    palette: Palette,
    interactive: bool,
    cx: &Context<Library>,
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
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.select_outline_row(index, window, cx)
                }))
        })
        .children(row.label.iter().map(|part| {
            match part {
                OutlineLabel::Text(text) => div()
                    .min_w(px(0.))
                    .whitespace_normal()
                    .child(text.clone())
                    .into_any_element(),
                OutlineLabel::Formula { source, .. } => match part.formula_image(theme) {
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
    context: Arc<KatexContext>,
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
                        let _ = part.formula_image(theme);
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
    context: &Arc<KatexContext>,
    retired: &Arc<Mutex<Vec<Arc<RenderImage>>>>,
) -> Arc<[OutlineLabel]> {
    title_parts(title)
        .into_iter()
        .map(|part| match part {
            TitlePart::Text(text) => OutlineLabel::Text(text.to_owned().into()),
            TitlePart::Math { formula, source } => match render_formula(context, formula, theme) {
                Some(image) => OutlineLabel::Formula {
                    formula: formula.to_owned().into(),
                    source: source.to_owned().into(),
                    context: context.clone(),
                    rendered: Mutex::new(Some((theme, Some(image)))),
                    retired: retired.clone(),
                },
                None => OutlineLabel::Text(source.to_owned().into()),
            },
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
    let directory = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut stage = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(stage, "{}", f32::from(height))?;
    stage.flush()?;
    stage.as_file().sync_all()?;
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app, workspace_motion::LAYOUT_DURATION};
    use gpui::{Modifiers, TestAppContext};
    use gpui_component::input::Position;
    use refract_native::create_project;

    #[gpui::test]
    fn outline_renders_math_and_follows_new_headings(cx: &mut TestAppContext) {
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
            let rows = &library.read(app).outline.rows;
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
        cx.update(|_, app| {
            let rows = &library.read(app).outline.rows;
            let images = rows
                .iter()
                .flat_map(|row| row.images())
                .map(|image| image.id)
                .collect::<Vec<_>>();
            assert_ne!(images, initial_images);
            for part in rows[1].label.iter() {
                if let OutlineLabel::Formula { rendered, .. } = part {
                    assert_eq!(
                        rendered.lock().unwrap().as_ref().map(|(theme, _)| *theme),
                        Some(other_theme)
                    );
                }
            }
        });
        cx.update(|_, app| gpui_component::Theme::change(initial_mode, None, app));
        cx.refresh().unwrap();
    }

    #[gpui::test]
    fn outline_divider_resizes_and_remembers_its_height(cx: &mut TestAppContext) {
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
                assert!(view.outline.rows_focus.contains_focused(window, cx));
                view.toggle_outline(window, cx);
                assert!(view.outline.toggle_focus.is_focused(window));
            });
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("outline-toggle").unwrap(), opened);
        cx.update(|window, app| {
            let outline = &library.read(app).outline;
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
            assert!(library.read(app).outline.expanded);
            app.set_reduce_motion(true);
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("outline-list").unwrap().size.height, taller);
        assert_eq!(cx.debug_bounds("outline-toggle").unwrap(), opened);
        cx.simulate_click(opened.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("outline-list").is_none());
    }
}
