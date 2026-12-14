use super::{Library, Palette, PdfViewport, Zoom};
use crate::workspace_motion::layout_progress;
use gpui::{
    App, BoxShadow, Context, Entity, Focusable, KeyBinding, KeyDownEvent, Subscription, Window,
    actions, div, point, prelude::*, px, rgb, svg,
};
use gpui_component::{
    input::{Input, InputEvent, InputState, SelectAll},
    tooltip::Tooltip,
};
use std::time::Instant;

const FIT_SEGMENT_WIDTH: f32 = 58.;
const FIT_SEGMENT_HEIGHT: f32 = 28.;

#[derive(Clone, Copy)]
struct IndicatorFrame {
    position: f32,
    opacity: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum FitMode {
    Width,
    Page,
    Custom,
}

#[derive(Clone, Copy)]
pub(super) struct FitIndicator {
    from: IndicatorFrame,
    to: IndicatorFrame,
    mode: FitMode,
    started: Option<Instant>,
}

impl FitIndicator {
    fn frame(self, now: Instant) -> (IndicatorFrame, bool) {
        let Some(progress) = self.started.and_then(|start| layout_progress(start, now)) else {
            return (self.to, false);
        };
        (
            IndicatorFrame {
                position: self.from.position + (self.to.position - self.from.position) * progress,
                opacity: self.from.opacity + (self.to.opacity - self.from.opacity) * progress,
            },
            true,
        )
    }

    fn update(previous: Option<Self>, mode: FitMode, now: Instant, animate: bool) -> Self {
        if let Some(previous) = previous
            && previous.mode == mode
            && animate
        {
            return previous;
        }
        let current = previous.map(|indicator| indicator.frame(now).0);
        let to = IndicatorFrame {
            position: match mode {
                FitMode::Width => 0.,
                FitMode::Page => 1.,
                FitMode::Custom => current.map_or(0., |frame| frame.position),
            },
            opacity: if mode == FitMode::Custom { 0. } else { 1. },
        };
        let from = current.map(|frame| {
            if frame.opacity == 0. {
                IndicatorFrame {
                    position: to.position,
                    ..frame
                }
            } else {
                frame
            }
        });
        Self {
            from: from.unwrap_or(to),
            to,
            mode,
            started: from
                .filter(|frame| {
                    animate && (frame.position != to.position || frame.opacity != to.opacity)
                })
                .map(|_| now),
        }
    }
}

const PAGE_EDIT_WIDTH: f32 = 36.;
const PAGE_SEPARATOR_WIDTH: f32 = 6.;
const PAGE_READOUT_GAP: f32 = 2.;

fn page_number_width(count: usize) -> f32 {
    (count.max(1).ilog10() + 1) as f32 * 8. + 10.
}

#[derive(Clone, Copy)]
pub(super) struct PageNumberMotion {
    start: Instant,
    from: f32,
    to: f32,
}

impl PageNumberMotion {
    fn width(&self, now: Instant) -> Option<f32> {
        let progress = layout_progress(self.start, now)?;
        Some(self.from + (self.to - self.from) * progress)
    }
}

impl PdfViewport {
    fn animate_page_number(&mut self, opening: bool, window: &Window, cx: &App) {
        let compact = page_number_width(self.layout.pages.len());
        let expanded = PAGE_EDIT_WIDTH.max(compact);
        let (from, to) = if opening {
            (compact, expanded)
        } else {
            (expanded, compact)
        };
        let previous = self.page_number_motion.take();
        if !cx.reduce_motion() && window.is_visible() {
            let start = cx.background_executor().now();
            let from = previous
                .and_then(|motion| motion.width(start))
                .unwrap_or(from);
            if from != to {
                self.page_number_motion
                    .set(Some(PageNumberMotion { start, from, to }));
            }
        }
    }
}

actions!(refract_pdf, [SubmitPage, CancelPage]);

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", SubmitPage, Some("RefractPdfPage > Input")),
        KeyBinding::new("escape", CancelPage, Some("RefractPdfPage > Input")),
    ]);
}

pub(super) struct PageEdit {
    input: Entity<InputState>,
    invalid: bool,
    _events: Subscription,
}

impl Library {
    fn change_pdf_page(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let visible = self.pdf_is_visible(window);
        let sidebar_moving = selection.sidebar_slide.get().is_some();
        let sequence = self.project_open_sequence;
        selection.build.preview.update(cx, |preview, cx| {
            if preview.layout.pages.is_empty() {
                return;
            }
            let index = preview
                .page
                .saturating_add_signed(delta)
                .min(preview.layout.pages.len().saturating_sub(1) as u32);
            preview.go_to_page(index, window);
            preview.start_frame(window, cx, visible, sidebar_moving, sequence);
            cx.notify();
        });
        // The header readout lives in the Library tree; refresh it for
        // this discrete click. Page renders themselves stay on the
        // preview entity.
        cx.notify();
    }

    fn change_pdf_zoom(&mut self, zoom: Zoom, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let visible = self.pdf_is_visible(window);
            let sidebar_moving = selection.sidebar_slide.get().is_some();
            let sequence = self.project_open_sequence;
            selection.build.preview.update(cx, |preview, cx| {
                if matches!(zoom, Zoom::Percentage(_)) {
                    preview.resize_pages(zoom, window);
                } else {
                    preview.change_fit_zoom(zoom, window, cx);
                }
                preview.start_frame(window, cx, visible, sidebar_moving, sequence);
                cx.notify();
            });
            cx.notify();
        }
    }

    fn fit_pdf_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let fit = selection.build.preview.read(cx).fit_page_zoom();
        if let Some(zoom) = fit {
            self.change_pdf_zoom(zoom, window, cx);
        }
    }

    fn edit_pdf_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let preview = selection.build.preview.clone();
        let value = (preview.read(cx).page + 1).to_string();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
        let events = cx.subscribe_in(&input, window, |library, input, event, window, cx| {
            let Some(selection) = &library.selection else {
                return;
            };
            let preview = selection.build.preview.clone();
            let is_current = preview
                .read(cx)
                .page_edit
                .as_ref()
                .is_some_and(|edit| &edit.input == input);
            if !is_current {
                return;
            }
            match event {
                InputEvent::Blur => {
                    library.finish_pdf_page_edit(false, window, cx);
                    return;
                }
                InputEvent::Change => {
                    preview.update(cx, |preview, _| {
                        if let Some(edit) = &mut preview.page_edit {
                            edit.invalid = false;
                        }
                    });
                }
                _ => return,
            }
            cx.notify();
        });
        preview.update(cx, |preview, cx| {
            preview.page_edit = Some(PageEdit {
                input: input.clone(),
                invalid: false,
                _events: events,
            });
            preview.animate_page_number(true, window, cx);
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let focus = input.read(cx).focus_handle(cx);
        window.defer(cx, move |window, app| {
            if focus.is_focused(window) {
                window.draw(app).clear(app);
                focus.dispatch_action(&SelectAll, window, app);
            }
        });
        cx.notify();
    }

    fn submit_pdf_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let preview = selection.build.preview.clone();
        let Some(edit_input) = preview
            .read(cx)
            .page_edit
            .as_ref()
            .map(|edit| edit.input.clone())
        else {
            return;
        };
        let value = edit_input.read(cx).value();
        let current = value.trim();
        let index = current
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(current)
            .and_then(|value| value.parse::<u32>().ok())
            .and_then(|page| page.checked_sub(1))
            .filter(|&index| (index as usize) < preview.read(cx).layout.pages.len());
        if let Some(index) = index {
            let visible = self.pdf_is_visible(window);
            let sidebar_moving = selection.sidebar_slide.get().is_some();
            let sequence = self.project_open_sequence;
            preview.update(cx, |preview, cx| {
                preview.go_to_page(index, window);
                preview.start_frame(window, cx, visible, sidebar_moving, sequence);
                cx.notify();
            });
            self.finish_pdf_page_edit(true, window, cx);
        } else {
            preview.update(cx, |preview, _| {
                if let Some(edit) = &mut preview.page_edit {
                    edit.invalid = true;
                }
            });
            edit_input
                .read(cx)
                .focus_handle(cx)
                .dispatch_action(&SelectAll, window, cx);
            cx.notify();
        }
    }

    fn finish_pdf_page_edit(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let preview = selection.build.preview.clone();
        let finished = preview.update(cx, |preview, cx| {
            let edit = preview.page_edit.take()?;
            preview.animate_page_number(false, window, cx);
            let input_focused = edit.input.read(cx).focus_handle(cx).is_focused(window);
            Some((preview.page_focus.clone(), input_focused))
        });
        let Some((page_focus, input_focused)) = finished else {
            return;
        };
        if restore_focus && let Some(focus) = &page_focus {
            window.focus(focus, cx);
        } else if input_focused {
            window.blur(cx);
        }
        cx.notify();
    }

    fn step_pdf_zoom(&mut self, delta: i16, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let zoom = selection
                .build
                .preview
                .read(cx)
                .zoom
                .percentage()
                .saturating_add_signed(delta)
                .clamp(25, 250);
            self.change_pdf_zoom(Zoom::Percentage(zoom), window, cx);
        }
    }

    pub(crate) fn pdf_controls(
        &self,
        view: &PdfViewport,
        pane_width: f32,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
        download: impl IntoElement,
    ) -> Vec<gpui::Div> {
        let count = view.layout.pages.len() as u32;
        let (draft_mode, draft_pending) =
            self.selection.as_ref().map_or((false, false), |selection| {
                (
                    selection
                        .project_settings
                        .draft_mode(selection.project.draft_mode()),
                    selection.project_settings.draft_pending(),
                )
            });
        let narrow = pane_width <= 680.;
        let very_narrow = pane_width <= 560.;
        if count == 0 {
            return vec![
                div()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(draft_mode_button(
                        draft_mode,
                        draft_pending,
                        very_narrow,
                        palette,
                        cx,
                    ))
                    .child(download),
            ];
        }
        let compact_page_width = page_number_width(count as usize);
        // Only reserve the wider edit width while the page editor is open
        // (or outside the very-narrow tier, where keeping the readout
        // width stable matters more than the saved pixels); otherwise
        // the readout matches the compact current-page button.
        let current_page_width = if view.page_edit.is_some() || !very_narrow {
            PAGE_EDIT_WIDTH.max(compact_page_width)
        } else {
            compact_page_width
        };
        let page_readout_width =
            current_page_width + compact_page_width + PAGE_SEPARATOR_WIDTH + 2. * PAGE_READOUT_GAP;
        let group_margin = if very_narrow {
            0.
        } else if narrow {
            1.
        } else {
            12.
        };
        let zoom = view.zoom.percentage();
        let label = if view.zoom == Zoom::FitWidth {
            "Fit".to_owned()
        } else {
            format!("{zoom}%")
        };
        let zoom_gap = if very_narrow {
            2.
        } else if narrow {
            3.
        } else {
            6.
        };
        let zoom_readout_width = if very_narrow {
            28.
        } else if narrow {
            30.
        } else {
            34.
        };
        let icon_button_size = if very_narrow { 24. } else { 28. };
        let zoom_group_width = icon_button_size * 2. + zoom_gap * 2. + zoom_readout_width;
        let fit_segment_width = if very_narrow { 54. } else { FIT_SEGMENT_WIDTH };
        let fit_mode = match view.zoom {
            Zoom::FitWidth => FitMode::Width,
            Zoom::FitPage(_) => FitMode::Page,
            Zoom::Percentage(_) => FitMode::Custom,
        };
        let now = cx.background_executor().now();
        let indicator = FitIndicator::update(
            view.fit_indicator.get(),
            fit_mode,
            now,
            !cx.reduce_motion() && window.is_visible(),
        );
        view.fit_indicator.set(Some(indicator));
        let (indicator, animating) = indicator.frame(now);
        if animating {
            window.request_animation_frame();
        }
        vec![
            div()
                .flex()
                .flex_none()
                .items_center()
                .ml(px(group_margin))
                .child(
                    pdf_button(
                        "pdf-prev",
                        "Previous compiled PDF page",
                        view.page > 0,
                        very_narrow,
                        palette,
                        cx,
                        |library, window, cx| library.change_pdf_page(-1, window, cx),
                    )
                    .child(pdf_icon("refract/chevron-left.svg", palette)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(page_readout_width))
                        .gap(px(PAGE_READOUT_GAP))
                        .child(self.pdf_page_number(view, window, palette, cx))
                        .child(
                            div()
                                .w(px(PAGE_SEPARATOR_WIDTH))
                                .text_center()
                                .text_color(rgb(palette.muted))
                                .child("/"),
                        )
                        .child(
                            div()
                                .w(px(compact_page_width))
                                .text_center()
                                .child(count.to_string()),
                        ),
                )
                .child(
                    pdf_button(
                        "pdf-next",
                        "Next compiled PDF page",
                        view.page < count - 1,
                        very_narrow,
                        palette,
                        cx,
                        |library, window, cx| library.change_pdf_page(1, window, cx),
                    )
                    .child(pdf_icon("refract/chevron-right.svg", palette)),
                ),
            div()
                .flex()
                .flex_none()
                .w(px(zoom_group_width))
                .items_center()
                .gap(px(zoom_gap))
                .ml(px(group_margin))
                .child(
                    pdf_button(
                        "pdf-zoom-out",
                        "Zoom out compiled PDF",
                        zoom > 25,
                        very_narrow,
                        palette,
                        cx,
                        |library, window, cx| library.step_pdf_zoom(-25, window, cx),
                    )
                    .child(pdf_icon("refract/minus.svg", palette)),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(zoom_readout_width))
                        .text_center()
                        .child(label),
                )
                .child(
                    pdf_button(
                        "pdf-zoom-in",
                        "Zoom in compiled PDF",
                        zoom < 250,
                        very_narrow,
                        palette,
                        cx,
                        |library, window, cx| library.step_pdf_zoom(25, window, cx),
                    )
                    .child(pdf_icon("refract/plus.svg", palette)),
                ),
            div()
                .flex()
                .flex_none()
                .items_center()
                .ml_auto()
                .gap(px(6.))
                .child(draft_mode_button(
                    draft_mode,
                    draft_pending,
                    very_narrow,
                    palette,
                    cx,
                ))
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .p(px(2.))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .rounded(px(8.))
                        .when(indicator.opacity > 0., |group| {
                            group.child(
                                div()
                                    .absolute()
                                    .left(px(2. + fit_segment_width * indicator.position))
                                    .top(px(2.))
                                    .w(px(fit_segment_width))
                                    .h(px(FIT_SEGMENT_HEIGHT))
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(rgb(palette.input_border))
                                    .bg(rgb(palette.selection))
                                    .opacity(indicator.opacity),
                            )
                        })
                        .child(fit_button(
                            pdf_button_base(
                                "pdf-fit-width",
                                "Fit PDF to width",
                                true,
                                palette,
                                cx,
                                |library, window, cx| {
                                    library.change_pdf_zoom(Zoom::FitWidth, window, cx)
                                },
                            ),
                            "Width",
                            "refract/fit-width.svg",
                            fit_mode == FitMode::Width,
                            fit_segment_width,
                            palette,
                        ))
                        .child(fit_button(
                            pdf_button_base(
                                "pdf-fit-page",
                                "Fit PDF page to view",
                                true,
                                palette,
                                cx,
                                Self::fit_pdf_page,
                            ),
                            "Page",
                            "refract/fit-page.svg",
                            fit_mode == FitMode::Page,
                            fit_segment_width,
                            palette,
                        )),
                )
                .child(download),
        ]
    }

    fn pdf_page_number(
        &self,
        view: &PdfViewport,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let compact = page_number_width(view.layout.pages.len());
        let target = if view.page_edit.is_some() {
            PAGE_EDIT_WIDTH.max(compact)
        } else {
            compact
        };
        let width = view
            .page_number_motion
            .get()
            .filter(|motion| !cx.reduce_motion() && window.is_visible() && motion.to == target)
            .and_then(|motion| motion.width(cx.background_executor().now()))
            .inspect(|_width| {
                window.request_animation_frame();
            })
            .unwrap_or_else(|| {
                view.page_number_motion.set(None);
                target
            });
        if let Some(edit) = &view.page_edit {
            return div()
                .key_context("RefractPdfPage")
                .on_action(cx.listener(|view, _: &SubmitPage, window, cx| {
                    view.submit_pdf_page(window, cx);
                }))
                .on_action(cx.listener(|view, _: &CancelPage, window, cx| {
                    view.finish_pdf_page_edit(true, window, cx);
                }))
                .on_mouse_down_out(cx.listener(|view, _, window, cx| {
                    view.finish_pdf_page_edit(false, window, cx);
                }))
                .id("pdf-page-edit")
                .debug_selector(|| "pdf-page-edit".to_owned())
                .flex_none()
                .w(px(width))
                .h(px(28.))
                .overflow_hidden()
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(if edit.invalid {
                    palette.warning
                } else {
                    palette.focus
                }))
                .child(
                    Input::new(&edit.input)
                        .aria_label("Go to compiled PDF page")
                        .appearance(false)
                        .px(px(2.))
                        .pt(px(0.))
                        // Align the single-line editor baseline with the page button.
                        .pb(px(6.))
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_center()
                        .tab_index(5)
                        .h_full()
                        .w_full(),
                )
                .into_any_element();
        }
        pdf_button(
            "pdf-current-page",
            "Change compiled PDF page",
            true,
            false,
            palette,
            cx,
            Self::edit_pdf_page,
        )
        .min_w(px(0.))
        .w(px(width))
        .border_1()
        .border_color(rgb(palette.border))
        .text_center()
        .text_size(px(12.))
        .line_height(px(16.))
        .child((view.page + 1).to_string())
        .when_some(view.page_focus.as_ref(), |button, focus| {
            button.track_focus(focus)
        })
        .into_any_element()
    }
}

fn pdf_button(
    id: &'static str,
    title: &'static str,
    enabled: bool,
    compact: bool,
    palette: Palette,
    cx: &Context<Library>,
    activate: fn(&mut Library, &mut Window, &mut Context<Library>),
) -> gpui::Stateful<gpui::Div> {
    pdf_button_base(id, title, enabled, palette, cx, activate)
        .when(compact, |button| {
            button.w(px(24.)).h(px(24.)).min_w(px(24.)).min_h(px(24.))
        })
        .when(enabled, |button| {
            button.hover(move |style| style.bg(rgb(palette.selection)))
        })
}

fn pdf_button_base(
    id: &'static str,
    title: &'static str,
    enabled: bool,
    palette: Palette,
    cx: &Context<Library>,
    activate: fn(&mut Library, &mut Window, &mut Context<Library>),
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(title)
        .debug_selector(|| id.to_owned())
        .min_w(px(28.))
        .min_h(px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .px(px(5.))
        .py(px(3.))
        .rounded(px(6.))
        .tooltip(move |window, cx| Tooltip::new(title).build(window, cx))
        .when(!enabled, |button| button.opacity(0.45))
        .when(enabled, |button| {
            button
                .tab_index(5)
                .cursor_pointer()
                .focus_visible(move |style| {
                    style.shadow(vec![
                        BoxShadow {
                            color: rgb(palette.accent).into(),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(0.),
                            spread_radius: px(4.),
                            inset: false,
                        },
                        BoxShadow {
                            color: rgb(palette.canvas).into(),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(0.),
                            spread_radius: px(2.),
                            inset: false,
                        },
                    ])
                })
                .on_click(cx.listener(move |library, _, window, cx| activate(library, window, cx)))
                .on_key_down(
                    cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                            activate(library, window, cx);
                        }
                    }),
                )
        })
}

fn draft_mode_button(
    draft_mode: bool,
    draft_pending: bool,
    very_narrow: bool,
    palette: Palette,
    cx: &Context<Library>,
) -> gpui::Stateful<gpui::Div> {
    let title = if draft_mode {
        "Draft mode: On — image placeholders for faster compilation"
    } else {
        "Draft mode: Off — image placeholders for faster compilation"
    };
    let icon_color = if draft_mode {
        palette.text
    } else {
        palette.muted
    };
    pdf_button_base(
        "pdf-draft-mode",
        title,
        !draft_pending,
        palette,
        cx,
        Library::toggle_draft_mode,
    )
    .w(px(if very_narrow { 24. } else { 28. }))
    .h(px(if very_narrow { 24. } else { 28. }))
    .group("pdf-draft-mode")
    .aria_toggled(draft_mode.into())
    .text_color(rgb(icon_color))
    .border_1()
    .when(!draft_mode, |button| {
        button.border_color(gpui::transparent_black())
    })
    .when(draft_mode, |button| {
        button
            .bg(rgb(palette.selection))
            .border_color(rgb(palette.input_border))
    })
    .when(!draft_pending, |button| {
        if draft_mode {
            button.hover(move |style| style.bg(rgb(palette.hover)))
        } else {
            button.hover(move |style| style.bg(rgb(palette.selection)))
        }
    })
    .child(
        svg()
            .path("refract/draft-mode.svg")
            .size(px(16.))
            .text_color(rgb(icon_color))
            .when(!draft_pending && !draft_mode, |icon| {
                icon.group_hover("pdf-draft-mode", move |style| {
                    style.text_color(rgb(palette.text))
                })
            }),
    )
}

fn pdf_icon(path: &'static str, palette: Palette) -> impl IntoElement {
    svg()
        .path(path)
        .size(px(18.))
        .text_color(rgb(palette.muted))
}

fn fit_button(
    button: gpui::Stateful<gpui::Div>,
    label: &'static str,
    icon: &'static str,
    active: bool,
    width: f32,
    palette: Palette,
) -> impl IntoElement {
    let color = rgb(if active { palette.text } else { palette.muted });
    button
        .w(px(width))
        .h(px(FIT_SEGMENT_HEIGHT))
        .gap(px(4.))
        .text_size(px(11.))
        .aria_toggled(active.into())
        .text_color(color)
        .hover(move |style| style.text_color(rgb(palette.text)))
        .child(svg().path(icon).size(px(14.)).text_color(color))
        .child(label)
}

#[cfg(test)]
#[test]
fn fit_indicator_retargets_from_the_visible_frame() {
    use crate::workspace_motion::LAYOUT_DURATION;

    let start = Instant::now();
    let width = FitIndicator::update(None, FitMode::Width, start, true);
    let slide = FitIndicator::update(Some(width), FitMode::Page, start, true);
    let mid_slide = start + LAYOUT_DURATION / 3;
    let (visible, moving) = slide.frame(mid_slide);
    assert!(moving && (0.0..1.0).contains(&visible.position) && visible.position > 0.);

    let reverse = FitIndicator::update(Some(slide), FitMode::Width, mid_slide, true);
    assert_eq!(reverse.frame(mid_slide).0.position, visible.position);
    let mid_reverse = mid_slide + LAYOUT_DURATION / 3;
    let (visible, _) = reverse.frame(mid_reverse);
    let fade = FitIndicator::update(Some(reverse), FitMode::Custom, mid_reverse, true);
    let mid_fade = mid_reverse + LAYOUT_DURATION / 3;
    let (fading, moving) = fade.frame(mid_fade);
    assert!(moving && fading.opacity > 0. && fading.opacity < 1.);
    assert_eq!(fading.position, visible.position);

    let resumed = FitIndicator::update(Some(fade), FitMode::Page, mid_fade, true);
    let (frame, _) = resumed.frame(mid_fade);
    assert_eq!(frame.position, fading.position);
    assert_eq!(frame.opacity, fading.opacity);
    let end = mid_fade + LAYOUT_DURATION;
    let (frame, moving) = resumed.frame(end);
    assert!(!moving);
    assert_eq!((frame.position, frame.opacity), (1., 1.));
    assert_eq!(fade.frame(end).0.opacity, 0.);

    let reduced = FitIndicator::update(Some(resumed), FitMode::Width, mid_fade, false);
    let (frame, moving) = reduced.frame(mid_fade);
    assert!(!moving);
    assert_eq!((frame.position, frame.opacity), (0., 1.));
}

#[cfg(all(test, feature = "ui-tests", windows))]
mod tests {
    use super::PAGE_EDIT_WIDTH;
    use super::*;
    use crate::initialize_app;
    use gpui::{Modifiers, TestAppContext, px};
    use refract_native::{
        Project, create_project,
        tex::{BuildResult, build_settings},
    };
    use std::{fs, io, path::Path, sync::atomic::AtomicBool};

    fn fixture_compile(
        projects: &Path,
        project: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        let config = build_settings(projects, project)?;
        let path = projects.join(&project.id).join(".refract-build/main.pdf");
        let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 900] /Resources << >> /Contents 6 0 R >>";
        let stream = format!(
            "% draft={}\n0.2 0.4 0.7 rg\n10 30 170 100 re f\n",
            config.draft_mode
        );
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
            page.into(),
            page.into(),
            page.into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let bytes = crate::pdf_test_fixture::document(&objects);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, bytes)?;
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: String::new(),
            pdf: Some(path),
            cancelled: false,
        })
    }

    fn fixture_failed_compile(
        _: &Path,
        _: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        Err(io::Error::other("fixture build failure"))
    }

    fn fixture_compile_100_pages(
        projects: &Path,
        project: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        let config = build_settings(projects, project)?;
        let path = projects.join(&project.id).join(".refract-build/main.pdf");
        let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 900] /Resources << >> /Contents 103 0 R >>";
        let kids = (0..100)
            .map(|index| format!("{} 0 R", index + 3))
            .collect::<Vec<_>>()
            .join(" ");
        let stream = format!(
            "% draft={}\n0.2 0.4 0.7 rg\n10 30 170 100 re f\n",
            config.draft_mode
        );
        let mut objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!("<< /Type /Pages /Kids [{kids}] /Count 100 >>"),
        ];
        objects.extend((0..100).map(|_| page.to_string()));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}endstream",
            stream.len()
        ));
        let bytes = crate::pdf_test_fixture::document(&objects);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, bytes)?;
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: String::new(),
            pdf: Some(path),
            cancelled: false,
        })
    }

    #[gpui::test]
    fn fit_buttons_animate_pdf_page_width_in_both_directions(cx: &mut TestAppContext) {
        use crate::workspace_motion::LAYOUT_DURATION;

        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let snapshot = |_: &mut Window, app: &mut App| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            (
                preview.layout.pages[0].width,
                preview.frames[&0].raster.image.clone(),
            )
        };
        let (width, bitmap) = cx.update(snapshot);
        let page = cx.debug_bounds("pdf-fit-page").unwrap().center();
        cx.simulate_click(page, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.update(snapshot).0, width);

        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let (shrinking, scaled_bitmap) = cx.update(snapshot);
        assert!(shrinking < width);
        assert!(std::sync::Arc::ptr_eq(&bitmap, &scaled_bitmap));

        let fit_width = cx.debug_bounds("pdf-fit-width").unwrap().center();
        cx.simulate_click(fit_width, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.update(snapshot).0, shrinking);
        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let growing = cx.update(snapshot).0;
        assert!(shrinking < growing && growing < width);
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert_eq!(cx.update(snapshot).0, width);

        cx.simulate_click(page, Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            let offset = preview.scroll.offset();
            preview
                .scroll
                .set_offset(point(offset.x, offset.y - px(42.)));
        });
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(
                preview.layout.pages[0].width,
                preview.request(0, 1.).width.unwrap()
            );
            assert_eq!(preview.scroll.offset().y, px(-42.));
        });
    }

    #[gpui::test]
    fn page_entry_validates_and_restores_keyboard_focus(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let compile = cx.debug_bounds("compile").unwrap();
        let previous = cx.debug_bounds("pdf-prev").unwrap();
        let zoom = cx.debug_bounds("pdf-zoom-in").unwrap();
        let fit = cx.debug_bounds("pdf-fit-width").unwrap();
        let fit_page = cx.debug_bounds("pdf-fit-page").unwrap();
        let download = cx.debug_bounds("download-pdf").unwrap();
        assert_eq!(compile.center().y, previous.center().y);
        let page_gap = previous.origin.x - (compile.origin.x + compile.size.width);
        assert!(page_gap == px(3.) || page_gap == px(18.), "{page_gap:?}");
        assert_eq!(previous.center().y, zoom.center().y);
        assert_eq!(zoom.center().y, fit.center().y);
        assert!(zoom.origin.x + zoom.size.width <= fit.origin.x);
        assert_eq!(fit_page.center().y, download.center().y);
        assert_eq!(
            download.origin.x - (fit_page.origin.x + fit_page.size.width),
            px(9.)
        );
        cx.update(|_, app| {
            let build = &library.read(app).selection.as_ref().unwrap().build;
            let preview = build.preview.read(app);
            assert_eq!(
                preview.layout.pages.len(),
                3,
                "PDF error: {:?}, build output: {:?}",
                preview.error,
                build.log()
            );
        });
        cx.simulate_click(zoom.center(), Modifiers::none());
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.zoom.percentage(), 150);
        });
        cx.simulate_keystrokes("space");
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.zoom.percentage(), 175);
        });
        let compact = cx.debug_bounds("pdf-current-page").unwrap();
        let page_button = compact.center();
        let next_button = cx.debug_bounds("pdf-next").unwrap();
        cx.simulate_click(page_button, Modifiers::none());
        assert_eq!(cx.debug_bounds("pdf-next").unwrap(), next_button);
        cx.executor()
            .advance_clock(crate::workspace_motion::LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let editing = cx.debug_bounds("pdf-page-edit").unwrap();
        assert!(editing.size.width > compact.size.width);
        assert!(editing.size.width < px(PAGE_EDIT_WIDTH));
        assert_eq!(cx.debug_bounds("pdf-next").unwrap(), next_button);
        cx.update(|_, app| app.set_reduce_motion(true));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("pdf-page-edit").unwrap().size.width,
            px(PAGE_EDIT_WIDTH)
        );
        cx.update(|_, app| app.set_reduce_motion(false));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("pdf-page-edit").unwrap().size.width,
            px(PAGE_EDIT_WIDTH)
        );
        cx.simulate_input("0");
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.page, 0);
            let edit = preview.page_edit.as_ref().unwrap();
            assert!(edit.invalid);
            assert_eq!(edit.input.read(app).value().as_ref(), "0");
        });
        cx.simulate_input("3");
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.page, 2);
            assert!(preview.page_edit.is_none());
            assert!(preview.page_focus.as_ref().unwrap().is_focused(window));
        });
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            assert!(
                library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .build
                    .preview
                    .read(app)
                    .page_edit
                    .is_some()
            );
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.page, 2);
            assert!(preview.page_edit.is_none());
            assert!(preview.page_focus.as_ref().unwrap().is_focused(window));
        });
        cx.simulate_click(page_button, Modifiers::none());
        cx.simulate_input("1");
        let outside = cx.debug_bounds("pdf-zoom-in").unwrap().center();
        cx.simulate_click(outside, Modifiers::none());
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.page, 2);
            assert!(preview.page_edit.is_none());
            assert_eq!(preview.zoom.percentage(), 200);
        });
        cx.refresh().unwrap();
        let zoom = cx.debug_bounds("pdf-zoom-in").unwrap();
        let fit_page = cx.debug_bounds("pdf-fit-page").unwrap();
        let fit_width = cx.debug_bounds("pdf-fit-width").unwrap();
        assert_eq!(fit_page.size, fit_width.size);
        assert_eq!(fit_page.origin.x, fit_width.origin.x + fit_width.size.width);
        for (button, expected) in [
            (fit_page, FitMode::Page),
            (fit_width, FitMode::Width),
            (zoom, FitMode::Custom),
        ] {
            cx.simulate_click(button.center(), Modifiers::none());
            cx.refresh().unwrap();
            cx.update(|_, app| {
                let preview = library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .build
                    .preview
                    .read(app);
                assert!(preview.fit_indicator.get().unwrap().mode == expected);
            });
        }
    }

    #[gpui::test]
    fn draft_mode_toggle_in_the_pdf_toolbar_compiles_without_project_info(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let id = project.id.clone();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        // With pages compiled, the toggle sits immediately to the left of
        // the Width | Page pill, and the pill-to-download spacing is intact.
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        let fit_width = cx.debug_bounds("pdf-fit-width").unwrap();
        let fit_page = cx.debug_bounds("pdf-fit-page").unwrap();
        let download = cx.debug_bounds("download-pdf").unwrap();
        assert_eq!(draft.center().y, fit_width.center().y);
        assert!(draft.origin.x + draft.size.width <= fit_width.origin.x);
        assert_eq!(
            download.origin.x - (fit_page.origin.x + fit_page.size.width),
            px(9.)
        );
        let assert_draft = |app: &mut App, expected: bool, marker: &str| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.project_info.is_none());
            assert_eq!(selection.project.draft_mode(), expected);
            assert!(!selection.project_settings.draft_pending());
            let pdf = selection.build.pdf().expect("draft mode should build");
            let bytes = fs::read(pdf).unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains(marker));
            let stored = refract_native::list_projects(&projects)
                .unwrap()
                .into_iter()
                .find(|record| record.id == id)
                .unwrap();
            assert_eq!(stored.draft_mode(), expected);
        };
        cx.update(|_, app| assert_draft(app, false, "% draft=false"));

        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| assert_draft(app, true, "% draft=true"));

        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| assert_draft(app, false, "% draft=false"));
    }

    #[gpui::test]
    fn draft_mode_toggle_is_available_without_a_compiled_pdf(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let id = project.id.clone();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_failed_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        // Before any page compiles the toggle renders beside Download PDF.
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        let download = cx.debug_bounds("download-pdf").unwrap();
        assert_eq!(draft.center().y, download.center().y);
        assert_eq!(
            download.origin.x - (draft.origin.x + draft.size.width),
            px(6.)
        );
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.build.preview.read(app).layout.pages.is_empty());
            assert!(selection.project_info.is_none());
            assert!(!selection.project.draft_mode());
        });

        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.build.preview.read(app).layout.pages.is_empty());
            assert!(selection.project.draft_mode());
            let stored = refract_native::list_projects(&projects)
                .unwrap()
                .into_iter()
                .find(|record| record.id == id)
                .unwrap();
            assert!(stored.draft_mode());
        });
        assert!(cx.debug_bounds("pdf-draft-mode").is_some());

        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(!selection.project.draft_mode());
            let stored = refract_native::list_projects(&projects)
                .unwrap()
                .into_iter()
                .find(|record| record.id == id)
                .unwrap();
            assert!(!stored.draft_mode());
        });
    }

    #[gpui::test]
    fn pdf_toolbar_stays_on_one_row_at_laptop_widths(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        for width in [1320., 1220.] {
            cx.simulate_resize(gpui::size(px(width), px(900.)));
            cx.refresh().unwrap();
            cx.run_until_parked();
            cx.refresh().unwrap();
            let compile = cx.debug_bounds("compile").unwrap();
            let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
            let fit_width = cx.debug_bounds("pdf-fit-width").unwrap();
            let fit_page = cx.debug_bounds("pdf-fit-page").unwrap();
            let download = cx.debug_bounds("download-pdf").unwrap();
            assert_eq!(
                compile.center().y,
                draft.center().y,
                "toolbar wrapped at window width {width}"
            );
            assert_eq!(draft.center().y, fit_width.center().y);
            assert_eq!(fit_width.center().y, download.center().y);
            // Draft Mode, Width | Page, and Download share one uniform gap:
            // group gap + pill border + pill padding on both sides.
            assert_eq!(
                fit_width.origin.x - (draft.origin.x + draft.size.width),
                px(9.),
                "draft-to-pill gap at window width {width}"
            );
            assert_eq!(
                download.origin.x - (fit_page.origin.x + fit_page.size.width),
                px(9.),
                "pill-to-download gap at window width {width}"
            );
        }
    }

    #[gpui::test]
    fn pdf_toolbar_stays_on_one_row_with_three_digit_page_counts(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.simulate_resize(gpui::size(px(1220.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile_100_pages);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(preview.layout.pages.len(), 100);
        });
        let compile = cx.debug_bounds("compile").unwrap();
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        let fit_width = cx.debug_bounds("pdf-fit-width").unwrap();
        let download = cx.debug_bounds("download-pdf").unwrap();
        assert_eq!(compile.center().y, draft.center().y);
        assert_eq!(draft.center().y, fit_width.center().y);
        assert_eq!(fit_width.center().y, download.center().y);
        assert_eq!(
            fit_width.origin.x - (draft.origin.x + draft.size.width),
            px(9.)
        );
    }

    #[gpui::test]
    fn draft_mode_keyboard_activation_toggles_draft_mode(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        let assert_draft = |app: &mut App, expected: bool| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.project.draft_mode(), expected);
            assert!(!selection.project_settings.draft_pending());
        };
        cx.update(|_, app| assert_draft(app, true));

        cx.simulate_keystrokes("space");
        cx.run_until_parked();
        cx.update(|_, app| assert_draft(app, false));

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|_, app| assert_draft(app, true));
    }

    #[gpui::test]
    fn failed_draft_mode_write_surfaces_the_error_in_the_preview_pane(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let id = project.id.clone();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        // Corrupt the metadata on disk so persisting draftMode fails.
        let metadata = projects.join(&id).join(".refract.json");
        let original = fs::read(&metadata).unwrap();
        fs::write(&metadata, b"not json").unwrap();
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(!selection.project.draft_mode());
            let error = selection.project_settings.error.as_deref().unwrap();
            assert!(
                error.contains("Couldn’t update project settings."),
                "{error}"
            );
        });
        assert!(cx.debug_bounds("project-settings-error").is_some());

        // Restoring valid metadata lets the next toggle succeed and clear it.
        fs::write(&metadata, &original).unwrap();
        let draft = cx.debug_bounds("pdf-draft-mode").unwrap();
        cx.simulate_click(draft.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.project.draft_mode());
            assert!(selection.project_settings.error.is_none());
        });
        assert!(cx.debug_bounds("project-settings-error").is_none());
    }
}
