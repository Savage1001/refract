use super::{
    Library, Palette, Selection,
    workspace_motion::{LAYOUT_DURATION, layout_ease},
};
use crate::math_image::{self, MathImage};
use gpui::{
    App, Context, DragMoveEvent, Entity, EntityId, FocusHandle, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Render, RenderImage, ScrollHandle, SharedString, Size,
    Task, Window, div, img, point, prelude::*, px, rgb, svg,
};
use gpui_component::input::{EditorState, RopeExt};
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
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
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
    motion: Cell<Option<OutlineMotion>>,
    pub(super) file_scroll: ScrollHandle,
}

#[derive(Clone, Copy)]
struct OutlineMeasurement {
    viewport: Size<Pixels>,
    sidebar_width: Pixels,
    height: Pixels,
}

#[derive(Clone, Copy)]
struct OutlineMotion {
    measurement: OutlineMeasurement,
    from: Pixels,
    to: Pixels,
    start: Instant,
    frame_time: Instant,
    paused_at: Option<Instant>,
}

impl OutlineMotion {
    fn height(self, now: Instant) -> Option<Pixels> {
        let elapsed = self
            .paused_at
            .unwrap_or(now)
            .saturating_duration_since(self.start);
        if elapsed >= LAYOUT_DURATION {
            return None;
        }
        let progress = layout_ease(elapsed.as_secs_f32() / LAYOUT_DURATION.as_secs_f32());
        Some(self.from + (self.to - self.from) * progress)
    }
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
    Formula { light: MathImage, dark: MathImage },
}

impl OutlineRow {
    fn images(&self) -> impl Iterator<Item = &Arc<RenderImage>> {
        self.label
            .iter()
            .filter_map(|part| match part {
                OutlineLabel::Text(_) => None,
                OutlineLabel::Formula { light, dark } => Some([&light.image, &dark.image]),
            })
            .flatten()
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
        let preferences = projects.with_file_name(".refract-native-outline-height");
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
            motion: Cell::default(),
            file_scroll: ScrollHandle::new(),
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
        self.settle_motion();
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
        self.rows = rows;
    }

    pub(super) fn settle_motion(&self) -> bool {
        self.motion.take().is_some()
    }

    pub(super) fn hold_motion(&self) {
        if let Some(mut motion) = self.motion.get()
            && motion.paused_at.is_none()
        {
            motion.paused_at = Some(motion.frame_time);
            self.motion.set(Some(motion));
        }
    }

    pub(super) fn resume_motion(&self, cx: &App) -> bool {
        let Some(mut motion) = self.motion.get() else {
            return false;
        };
        let Some(paused_at) = motion.paused_at.take() else {
            return false;
        };
        motion.start += cx
            .background_executor()
            .now()
            .saturating_duration_since(paused_at);
        self.motion.set(Some(motion));
        true
    }

    fn visible_height(
        &self,
        sidebar_width: Pixels,
        skip: bool,
        window: &Window,
        cx: &App,
    ) -> Option<(Pixels, Pixels)> {
        let mut motion = self.motion.get()?;
        if skip
            || motion.measurement.viewport != window.viewport_size()
            || motion.measurement.sidebar_width != sidebar_width
        {
            self.settle_motion();
            return None;
        }
        motion.frame_time = cx.background_executor().now();
        let Some(height) = motion.height(motion.frame_time) else {
            self.settle_motion();
            return None;
        };
        self.motion.set(Some(motion));
        if motion.paused_at.is_none() {
            window.request_animation_frame();
        }
        Some((height, motion.measurement.height))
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
        let source = editor.read(cx).value();
        let existing = self
            .outline
            .rows
            .iter()
            .map(|row| (row.title.clone(), row.label.clone()))
            .collect();
        let executor = cx.background_executor().clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = cancel.clone();
        let task = cx.spawn_in(window, async move |library, cx| {
            if !changed_file {
                executor.timer(EDIT_DELAY).await;
            }
            let rows = executor
                .spawn(async move { outline_rows(source.as_ref(), existing, &worker) })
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
        let visible_height = outline
            .motion
            .take()
            .and_then(|motion| motion.height(motion.frame_time))
            .unwrap_or(outline.scroll.bounds().size.height);
        let maximum = (visible_height + outline.file_scroll.bounds().size.height
            - MIN_FILE_TREE_HEIGHT)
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
        let previous = outline.motion.take();
        let viewport = window.viewport_size();
        let sidebar_width = px(self
            .workspace_layout
            .sidebar_width(f32::from(viewport.width)));
        if window.is_visible()
            && !cx.reduce_motion()
            && let Some(measurement) = outline
                .measurement
                .get()
                .filter(|m| m.viewport == viewport && m.sidebar_width == sidebar_width)
        {
            let now = cx.background_executor().now();
            let from =
                previous
                    .and_then(|motion| motion.height(now))
                    .unwrap_or(if outline.expanded {
                        px(0.)
                    } else {
                        measurement.height
                    });
            let to = if outline.expanded {
                measurement.height
            } else {
                px(0.)
            };
            if (from - to).abs() >= px(0.5) {
                outline.motion.set(Some(OutlineMotion {
                    measurement,
                    from,
                    to,
                    start: now,
                    frame_time: now,
                    paused_at: None,
                }));
            }
        }
        cx.notify();
    }

    pub(super) fn outline_pane(
        &self,
        selection: &Selection,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let outline = &self.outline;
        let expanded = outline.expanded;
        let viewport = window.viewport_size();
        let sidebar_width = px(self
            .workspace_layout
            .sidebar_width(f32::from(viewport.width)));
        let skip = cx.reduce_motion()
            || !window.is_visible()
            || (window.last_input_was_keyboard()
                && self.sidebar_body_focus.contains_focused(window, cx)
                && !outline.toggle_focus.is_focused(window));
        let motion = outline.visible_height(sidebar_width, skip, window, cx);
        let mode = if palette.canvas == 0x0a0a0a {
            Theme::Dark
        } else {
            Theme::Light
        };
        div()
            .id("outline")
            .relative()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .border_t_1()
            .border_color(rgb(palette.border))
            .mt_4()
            .pt_2()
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
                        svg()
                            .path(if expanded {
                                "refract/chevron-down.svg"
                            } else {
                                "refract/chevron-right.svg"
                            })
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
                                viewport,
                                sidebar_width,
                                height: scroll.bounds().size.height,
                            }));
                        })
                    })
                    .id("outline-list")
                    .debug_selector(|| "outline-list".into())
                    .track_scroll(&outline.scroll)
                    .min_h(px(0.))
                    .on_scroll(cx.listener(|view, _, _, cx| {
                        if view.outline.settle_motion() {
                            cx.notify();
                        }
                    }))
                    .when(expanded, |list| {
                        list.track_focus(&outline.rows_focus).overflow_y_scroll()
                    })
                    .when(!expanded, |list| list.overflow_hidden())
                    .when_some(
                        motion.map(|(_, full)| full).or(outline.height),
                        |list, height| list.h(height),
                    )
                    .when(selection.file.is_some(), |list| {
                        list.children(outline.rows.iter().enumerate().map(|(index, row)| {
                            outline_row(row, index, mode, palette, expanded, cx)
                        }))
                    });
                if let Some((visible, _)) = motion {
                    panel.child(
                        div()
                            .flex_none()
                            .h(visible)
                            .min_h(px(0.))
                            .overflow_hidden()
                            .child(list),
                    )
                } else {
                    panel.child(list)
                }
            })
    }

    fn outline_divider(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("outline-resize")
            .debug_selector(|| "outline-resize".into())
            .absolute()
            .top(px(-5.))
            .left_0()
            .right_0()
            .h(px(9.))
            .track_focus(&self.outline.divider_focus)
            .cursor_row_resize()
            .border_b_1()
            .border_color(gpui::transparent_black())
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

#[derive(Clone, Copy)]
enum Theme {
    Light,
    Dark,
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
                OutlineLabel::Formula { light, dark } => {
                    let formula = match theme {
                        Theme::Light => light,
                        Theme::Dark => dark,
                    };
                    img(formula.image.clone())
                        .w(formula.width)
                        .h(formula.height)
                        .relative()
                        .top(formula.depth)
                        .into_any_element()
                }
            }
        }))
}

fn outline_rows(
    source: &str,
    mut existing: HashMap<String, Arc<[OutlineLabel]>>,
    cancel: &AtomicBool,
) -> Vec<OutlineRow> {
    let mut math = None;
    sections(source)
        .into_iter()
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .map(|section| {
            let label = existing
                .entry(section.title.to_owned())
                .or_insert_with(|| {
                    title_parts(section.title)
                        .into_iter()
                        .map(|part| match part {
                            TitlePart::Text(text) => OutlineLabel::Text(text.to_owned().into()),
                            TitlePart::Math { formula, source } => render_formula(
                                math.get_or_insert_with(KatexContext::default),
                                formula,
                            )
                            .unwrap_or_else(|| OutlineLabel::Text(source.to_owned().into())),
                        })
                        .collect::<Vec<_>>()
                        .into()
                })
                .clone();
            OutlineRow {
                offset: section.offset,
                title: section.title.to_owned(),
                label,
            }
        })
        .collect()
}

fn render_formula(context: &KatexContext, formula: &str) -> Option<OutlineLabel> {
    Some(OutlineLabel::Formula {
        light: math_image::render(context, formula, false, MATH_FONT_SIZE, 0x71717b)?,
        dark: math_image::render(context, formula, false, MATH_FONT_SIZE, 0xa3a3a3)?,
    })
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
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app};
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
            read_height(&projects.with_file_name(".refract-native-outline-height")),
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
            assert!(outline.motion.get().is_some());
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
