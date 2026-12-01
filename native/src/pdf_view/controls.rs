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

const PAGE_EDIT_WIDTH: f32 = 40.;
const PAGE_SEPARATOR_WIDTH: f32 = 8.;
const PAGE_READOUT_GAP: f32 = 3.;

fn page_number_width(count: usize) -> f32 {
    (count.max(1).ilog10() + 1) as f32 * 8. + 16.
}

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
            self.page_number_motion = Some(PageNumberMotion { start, from, to });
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
        let Some(selection) = &mut self.selection else {
            return;
        };
        let preview = &mut selection.build.preview;
        if preview.layout.pages.is_empty() {
            return;
        }
        let index = preview
            .page
            .saturating_add_signed(delta)
            .min(preview.layout.pages.len().saturating_sub(1) as u32);
        preview.go_to_page(index, window);
        self.start_pdf_frame(window, cx);
        cx.notify();
    }

    fn change_pdf_zoom(&mut self, zoom: Zoom, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            selection.build.preview.resize_pages(zoom, window);
            self.start_pdf_frame(window, cx);
            cx.notify();
        }
    }

    fn fit_pdf_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = self
            .selection
            .as_mut()
            .map(|selection| &mut selection.build.preview)
        else {
            return;
        };
        if let Some(zoom) = preview.fit_page_zoom() {
            let page = preview.page;
            preview.resize_pages(zoom, window);
            preview.go_to_page(page, window);
            self.start_pdf_frame(window, cx);
            cx.notify();
        }
    }

    fn edit_pdf_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = self
            .selection
            .as_mut()
            .map(|selection| &mut selection.build.preview)
        else {
            return;
        };
        let value = (preview.page + 1).to_string();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
        let events = cx.subscribe_in(&input, window, |library, input, event, window, cx| {
            let Some(preview) = library
                .selection
                .as_mut()
                .map(|selection| &mut selection.build.preview)
            else {
                return;
            };
            let Some(edit) = preview
                .page_edit
                .as_mut()
                .filter(|edit| &edit.input == input)
            else {
                return;
            };
            match event {
                InputEvent::Blur => {
                    library.finish_pdf_page_edit(false, window, cx);
                    return;
                }
                InputEvent::Change => edit.invalid = false,
                _ => return,
            }
            cx.notify();
        });
        preview.page_edit = Some(PageEdit {
            input: input.clone(),
            invalid: false,
            _events: events,
        });
        preview.animate_page_number(true, window, cx);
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
        let Some(preview) = self
            .selection
            .as_mut()
            .map(|selection| &mut selection.build.preview)
        else {
            return;
        };
        let Some(edit) = &mut preview.page_edit else {
            return;
        };
        let value = edit.input.read(cx).value();
        let current = value.trim();
        let index = current
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(current)
            .and_then(|value| value.parse::<u32>().ok())
            .and_then(|page| page.checked_sub(1))
            .filter(|&index| (index as usize) < preview.layout.pages.len());
        if let Some(index) = index {
            preview.go_to_page(index, window);
            self.finish_pdf_page_edit(true, window, cx);
            self.start_pdf_frame(window, cx);
        } else {
            edit.invalid = true;
            edit.input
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
        if let Some(selection) = &mut self.selection {
            let preview = &mut selection.build.preview;
            let Some(edit) = preview.page_edit.take() else {
                return;
            };
            preview.animate_page_number(false, window, cx);
            if restore_focus && let Some(focus) = &preview.page_focus {
                window.focus(focus, cx);
            } else if edit.input.read(cx).focus_handle(cx).is_focused(window) {
                window.blur(cx);
            }
            cx.notify();
        }
    }

    fn step_pdf_zoom(&mut self, delta: i16, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let zoom = selection
                .build
                .preview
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
    ) -> Option<impl IntoElement> {
        let count = view.layout.pages.len() as u32;
        if count == 0 {
            return None;
        }
        let compact_page_width = page_number_width(count as usize);
        let page_readout_width = PAGE_EDIT_WIDTH.max(compact_page_width)
            + compact_page_width
            + PAGE_SEPARATOR_WIDTH
            + 2. * PAGE_READOUT_GAP;
        let narrow = pane_width <= 650.;
        let group_margin = if narrow { 6. } else { 12. };
        let zoom = view.zoom.percentage();
        let label = if view.zoom == Zoom::FitWidth {
            "Fit".to_owned()
        } else {
            format!("{zoom}%")
        };
        let zoom_readout_width = if view.zoom == Zoom::FitWidth {
            22.
        } else {
            34.
        };
        let zoom_group_width = 28. * 2. + 6. * 2. + zoom_readout_width;
        Some(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .max_w_full()
                .gap(px(6.))
                .mx(px(if narrow { 2. } else { 8. }))
                .text_size(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .child(
                            pdf_button(
                                "pdf-prev",
                                "Previous compiled PDF page",
                                view.page > 0,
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
                                palette,
                                cx,
                                |library, window, cx| library.change_pdf_page(1, window, cx),
                            )
                            .child(pdf_icon("refract/chevron-right.svg", palette)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .w(px(zoom_group_width))
                        .items_center()
                        .gap(px(6.))
                        .ml(px(group_margin))
                        .child(
                            pdf_button(
                                "pdf-zoom-out",
                                "Zoom out compiled PDF",
                                zoom > 25,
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
                                palette,
                                cx,
                                |library, window, cx| library.step_pdf_zoom(25, window, cx),
                            )
                            .child(pdf_icon("refract/plus.svg", palette)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .ml(px(group_margin))
                        .child(fit_button(
                            pdf_button(
                                "pdf-fit-width",
                                "Fit PDF to width",
                                true,
                                palette,
                                cx,
                                |library, window, cx| {
                                    library.change_pdf_zoom(Zoom::FitWidth, window, cx)
                                },
                            ),
                            "Fit width",
                            view.zoom == Zoom::FitWidth,
                            palette,
                        ))
                        .child(fit_button(
                            pdf_button(
                                "pdf-fit-page",
                                "Fit PDF page to view",
                                true,
                                palette,
                                cx,
                                Self::fit_pdf_page,
                            ),
                            "Fit page",
                            matches!(view.zoom, Zoom::FitPage(_)),
                            palette,
                        )),
                ),
        )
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
            .as_ref()
            .filter(|_| !cx.reduce_motion() && window.is_visible())
            .and_then(|motion| motion.width(cx.background_executor().now()))
            .map(|width| {
                window.request_animation_frame();
                width
            })
            .unwrap_or(target);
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
                .hover(move |style| style.bg(rgb(palette.selection)))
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

fn pdf_icon(path: &'static str, palette: Palette) -> impl IntoElement {
    svg()
        .path(path)
        .size(px(18.))
        .text_color(rgb(palette.muted))
}

fn fit_button(
    button: gpui::Stateful<gpui::Div>,
    label: &'static str,
    active: bool,
    palette: Palette,
) -> impl IntoElement {
    button
        .px(px(6.))
        .text_size(px(11.))
        .border_1()
        .aria_toggled(active.into())
        .border_color(if active {
            rgb(palette.input_border)
        } else {
            gpui::rgba(0)
        })
        .text_color(rgb(if active { palette.text } else { palette.muted }))
        .when(active, |button| button.bg(rgb(palette.selection)))
        .child(label)
}

#[cfg(all(test, feature = "ui-tests", windows))]
mod tests {
    use super::PAGE_EDIT_WIDTH;
    use super::*;
    use crate::initialize_app;
    use gpui::{Modifiers, TestAppContext, px};
    use gpui_component::Root;
    use refract_native::{Project, create_project, tex::BuildResult};
    use std::{fs, io, io::Write, path::Path, sync::atomic::AtomicBool};

    fn fixture_compile(
        projects: &Path,
        project: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        let path = projects.join(&project.id).join(".refract-build/main.pdf");
        let mut bytes = b"%PDF-1.4\n".to_vec();
        let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 900] /Resources << >> /Contents 6 0 R >>";
        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
            page.into(),
            page.into(),
            page.into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            writeln!(bytes, "{} 0 obj\n{object}\nendobj", index + 1)?;
        }
        let xref = bytes.len();
        write!(bytes, "xref\n0 7\n0000000000 65535 f \n")?;
        for offset in offsets {
            writeln!(bytes, "{offset:010} 00000 n ")?;
        }
        write!(
            bytes,
            "trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        )?;
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, bytes)?;
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: String::new(),
            pdf: Some(path),
        })
    }

    #[gpui::test]
    fn page_entry_validates_and_restores_keyboard_focus(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let zoom = cx.debug_bounds("pdf-zoom-in").unwrap();
        let fit = cx.debug_bounds("pdf-fit-width").unwrap();
        let same_row = zoom.origin.y < fit.origin.y + fit.size.height
            && fit.origin.y < zoom.origin.y + zoom.size.height;
        assert!(!same_row || zoom.origin.x + zoom.size.width <= fit.origin.x);
        cx.update(|_, app| {
            let build = &library.read(app).selection.as_ref().unwrap().build;
            assert_eq!(
                build.preview.layout.pages.len(),
                3,
                "PDF error: {:?}, build output: {:?}",
                build.preview.error,
                build.log()
            );
        });
        cx.simulate_click(zoom.center(), Modifiers::none());
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(preview.zoom.percentage(), 150);
        });
        cx.simulate_keystrokes("space");
        cx.update(|_, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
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
        cx.simulate_input("0");
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(preview.page, 0);
            let edit = preview.page_edit.as_ref().unwrap();
            assert!(edit.invalid);
            assert_eq!(edit.input.read(app).value().as_ref(), "0");
        });
        cx.simulate_input("3");
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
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
                    .page_edit
                    .is_some()
            );
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(preview.page, 2);
            assert!(preview.page_edit.is_none());
            assert!(preview.page_focus.as_ref().unwrap().is_focused(window));
        });
        cx.simulate_click(page_button, Modifiers::none());
        cx.simulate_input("1");
        let outside = cx.debug_bounds("pdf-zoom-in").unwrap().center();
        cx.simulate_click(outside, Modifiers::none());
        cx.update(|_, app| {
            let preview = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(preview.page, 2);
            assert!(preview.page_edit.is_none());
            assert_eq!(preview.zoom.percentage(), 200);
        });
    }
}
