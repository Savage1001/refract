use super::{
    DESKTOP_SCROLLBAR_WIDTH, Library, Palette, ProjectEntry, Selection, ToolsExpansion,
    desktop_scrollbar, monospace_font, workspace_tools::tool_button,
};
use gpui::{
    Context, Entity, FontWeight, HighlightStyle, ListHorizontalSizingBehavior, ScrollHandle,
    SharedString, StyledText, Subscription, UniformListScrollHandle, Window, div, prelude::*, px,
    rgb, uniform_list,
};
use gpui_component::{
    input::{Input, InputEvent, InputState},
    scroll::ScrollbarAxis,
};
use refract_native::tex::diagnostics::{DiagnosticLevel, diagnostic_level, diagnostic_source};
use std::{cell::RefCell, ops::Range, rc::Rc};

pub(super) struct BuildLogView {
    query: Entity<InputState>,
    pub(super) expanded: bool,
    issues_only: bool,
    wrap: bool,
    scroll: ScrollHandle,
    log_scroll: UniformListScrollHandle,
    cache: RefCell<BuildLogCache>,
    _query_change: Subscription,
}

impl BuildLogView {
    fn diagnostics(&self, generation: u64, text: &str, cacheable: bool) -> Rc<ParsedDiagnostics> {
        self.cache
            .borrow_mut()
            .diagnostics(generation, text, cacheable)
    }

    fn filtered_output(
        &self,
        generation: u64,
        text: &str,
        query: &str,
        issues_only: bool,
        palette: Palette,
        cacheable: bool,
    ) -> Rc<FilteredOutput> {
        self.cache.borrow_mut().filtered_output(
            generation,
            text,
            query,
            issues_only,
            palette,
            cacheable,
        )
    }
}

struct ParsedDiagnostics {
    errors: usize,
    warnings: usize,
    diagnostics: Vec<SharedString>,
    repeated: bool,
}

struct FilteredLine {
    text: SharedString,
    level: Option<DiagnosticLevel>,
}

#[derive(PartialEq)]
struct FilteredKey {
    generation: u64,
    query: SharedString,
    issues_only: bool,
    is_dark: bool,
    // The wrapped renderer embeds `palette.warning` in its highlights, and
    // a theme cross-fade changes that color without flipping `is_dark`
    // (the settled light palette shares the key of every mid-fade frame),
    // so the exact warning color must be part of the key.
    warning: u32,
}

type WrappedParts = (SharedString, Vec<(Range<usize>, HighlightStyle)>);

struct FilteredOutput {
    lines: Rc<[FilteredLine]>,
    widest_line: usize,
    is_dark: bool,
    // Joined text + highlight ranges for the wrapped renderer, built lazily
    // so the nowrap path never pays for a second copy of the whole log.
    wrapped: RefCell<Option<WrappedParts>>,
}

impl FilteredOutput {
    fn count(&self) -> usize {
        self.lines.len()
    }

    fn wrapped_parts(&self, palette: Palette) -> WrappedParts {
        // Cached highlights embed palette colors; the cache key guarantees
        // every call for a given output uses the same light/dark palette.
        debug_assert_eq!(palette.canvas == 0x0a0a0a, self.is_dark);
        if let Some(parts) = self.wrapped.borrow().as_ref() {
            return parts.clone();
        }
        let mut text =
            String::with_capacity(self.lines.iter().map(|line| line.text.len() + 1).sum());
        let mut highlights = Vec::new();
        for (index, line) in self.lines.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&line.text);
            if let Some(level) = line.level {
                highlights.push((
                    start..text.len(),
                    HighlightStyle {
                        color: Some(rgb(diagnostic_color(level, palette)).into()),
                        ..Default::default()
                    },
                ));
            }
        }
        let parts = (SharedString::from(text), highlights);
        *self.wrapped.borrow_mut() = Some(parts.clone());
        parts
    }
}

/// Last parsed diagnostics and filtered output, keyed so a render frame only
/// rescans the log when the build, filter, or theme actually changed.
#[derive(Default)]
struct BuildLogCache {
    diagnostics: Option<(u64, Rc<ParsedDiagnostics>)>,
    filtered: Option<(FilteredKey, Rc<FilteredOutput>)>,
}

impl BuildLogCache {
    // `cacheable` is false for fallback text ("Compiling…", "Changes pending
    // compilation"), which changes without an outcome_generation bump; those
    // strings are tiny, so parse them fresh instead of serving a stale entry.
    fn diagnostics(
        &mut self,
        generation: u64,
        text: &str,
        cacheable: bool,
    ) -> Rc<ParsedDiagnostics> {
        if !cacheable {
            return Rc::new(parse_diagnostics(text));
        }
        if let Some((cached_generation, parsed)) = &self.diagnostics
            && *cached_generation == generation
        {
            return parsed.clone();
        }
        let parsed = Rc::new(parse_diagnostics(text));
        self.diagnostics = Some((generation, parsed.clone()));
        parsed
    }

    fn filtered_output(
        &mut self,
        generation: u64,
        text: &str,
        query: &str,
        issues_only: bool,
        palette: Palette,
        cacheable: bool,
    ) -> Rc<FilteredOutput> {
        if !cacheable {
            return Rc::new(filter_lines(
                text,
                query,
                issues_only,
                palette.canvas == 0x0a0a0a,
            ));
        }
        let key = FilteredKey {
            generation,
            query: SharedString::from(query),
            issues_only,
            is_dark: palette.canvas == 0x0a0a0a,
            warning: palette.warning,
        };
        if let Some((cached_key, filtered)) = &self.filtered
            && *cached_key == key
        {
            return filtered.clone();
        }
        let filtered = Rc::new(filter_lines(
            text,
            query,
            issues_only,
            palette.canvas == 0x0a0a0a,
        ));
        self.filtered = Some((key, filtered.clone()));
        filtered
    }
}

fn parse_diagnostics(text: &str) -> ParsedDiagnostics {
    let mut errors = 0;
    let mut warnings = 0;
    let mut diagnostics: Vec<SharedString> = Vec::new();
    let mut repeated = false;
    for line in text.lines() {
        let Some(level) = diagnostic_level(line) else {
            continue;
        };
        match level {
            DiagnosticLevel::Error => errors += 1,
            DiagnosticLevel::Warning => warnings += 1,
        }
        if errors + warnings <= 20 {
            if diagnostics.iter().any(|seen| &**seen == line) {
                repeated = true;
            } else {
                diagnostics.push(SharedString::from(line));
            }
        }
    }
    ParsedDiagnostics {
        errors,
        warnings,
        diagnostics,
        repeated,
    }
}

fn filter_lines(text: &str, query: &str, issues_only: bool, is_dark: bool) -> FilteredOutput {
    let mut lines = Vec::new();
    let mut widest_line = 0;
    let mut widest_width = 0;
    for line in text.lines() {
        if !query.is_empty() && !line.to_lowercase().contains(query) {
            continue;
        }
        let level = diagnostic_level(line);
        if issues_only && level.is_none() {
            continue;
        }
        // Conservative monospace cell estimate (non-ASCII counts double) so
        // the line chosen to size horizontal scrolling is never narrower in
        // pixels than another matching line merely because of UTF-8 length.
        let width: usize = line.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        if width > widest_width {
            widest_width = width;
            widest_line = lines.len();
        }
        lines.push(FilteredLine {
            text: SharedString::from(line),
            level,
        });
    }
    FilteredOutput {
        lines: lines.into(),
        widest_line,
        is_dark,
        wrapped: RefCell::default(),
    }
}

const LOG_LINE_HEIGHT: f32 = 20.4;
const LOG_VIEWPORT_MAX_HEIGHT: f32 = 480.;

impl Library {
    pub(super) fn load_build_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.build_logs.is_none() {
            let query = cx.new(|cx| InputState::new(window, cx).placeholder("Filter output lines"));
            let query_change = cx.subscribe(&query, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            selection.build_logs = Some(BuildLogView {
                query,
                expanded: false,
                issues_only: false,
                wrap: true,
                scroll: ScrollHandle::new(),
                log_scroll: UniformListScrollHandle::new(),
                cache: RefCell::default(),
                _query_change: query_change,
            });
        }
        let expanded = selection
            .build_logs
            .as_ref()
            .is_some_and(|view| view.expanded);
        selection.update_tools_expansion(ToolsExpansion::Logs, expanded, window);
    }

    pub(super) fn build_output_pane(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let fallback = if self.build_task.is_some() {
            "Compiling…"
        } else if selection.build.queued {
            "Changes pending compilation"
        } else {
            ""
        };
        let logged = selection.build.log().filter(|log| !log.is_empty());
        let from_log = logged.is_some();
        let text = logged.unwrap_or(fallback);
        let generation = selection.build.outcome_generation;
        let parsed = match selection.build_logs.as_ref() {
            Some(view) => view.diagnostics(generation, text, from_log),
            None => Rc::new(parse_diagnostics(text)),
        };
        let (errors, warnings, diagnostics, repeated) = (
            parsed.errors,
            parsed.warnings,
            parsed.diagnostics.clone(),
            parsed.repeated,
        );
        let summary = if text.is_empty() {
            "No build output yet.".to_owned()
        } else {
            let error_label = if errors == 1 {
                "error line"
            } else {
                "error lines"
            };
            let warning_label = if warnings == 1 {
                "warning line"
            } else {
                "warning lines"
            };
            format!("{errors} detected {error_label} · {warnings} detected {warning_label}")
        };
        let diagnostics = div()
            .id("log-diagnostics")
            .flex()
            .flex_col()
            .when(repeated, |list| {
                list.child(
                    div()
                        .text_color(rgb(palette.muted))
                        .child("Repeated diagnostics remain in the full output."),
                )
            })
            .children(diagnostics.into_iter().enumerate().map(|(index, line)| {
                let source = diagnostic_source(&line).filter(|source| {
                    selection
                        .tree
                        .as_ref()
                        .and_then(|tree| tree.as_ref().ok())
                        .is_some_and(|tree| tree_has_file(tree, &source.file))
                });
                div()
                    .id(SharedString::from(format!("diagnostic-{index}")))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .my(px(12.))
                            .px(px(12.))
                            .py(px(10.))
                            .border_l(px(3.))
                            .border_color(rgb(palette.error))
                            .bg(rgb(palette.error_surface))
                            .text_size(px(12.))
                            .child(line),
                    )
                    .children(source.map(|source| {
                        let label = format!("Go to line {} in {}", source.line, source.file);
                        tool_button(
                            "diagnostic-source",
                            label,
                            false,
                            palette,
                            cx,
                            move |library, window, cx| {
                                library.jump_to_source_position(source.clone(), window, cx);
                            },
                        )
                    }))
            }));
        let view = selection.build_logs.as_ref();
        let body = div()
            .flex()
            .flex_col()
            .p(px(24.))
            .when(!cfg!(target_os = "macos"), |body| {
                body.pr(px(24.) + DESKTOP_SCROLLBAR_WIDTH)
            })
            .child(div().mb(px(20.)).child(crate::tool_heading("Build output")))
            .child(
                div()
                    .mb(px(12.))
                    .font_weight(FontWeight(550.))
                    .child(summary),
            )
            .child(diagnostics)
            .children(view.map(|view| raw_output(view, text, generation, from_log, palette, cx)));
        div()
            .id("build-output")
            .size_full()
            .relative()
            .child(
                div()
                    .id("build-output-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .when_some(view, |pane, view| pane.track_scroll(&view.scroll))
                    .child(body),
            )
            .children(
                view.map(|view| {
                    desktop_scrollbar(&view.scroll, palette).axis(ScrollbarAxis::Vertical)
                }),
            )
    }
}

fn raw_output(
    view: &BuildLogView,
    text: &str,
    generation: u64,
    from_log: bool,
    palette: Palette,
    cx: &Context<Library>,
) -> impl IntoElement {
    let disclosure = tool_button(
        "full-build-output",
        if view.expanded {
            "▾ Full build output"
        } else {
            "▸ Full build output"
        },
        false,
        palette,
        cx,
        |library, window, cx| {
            if let Some(selection) = &mut library.selection
                && let Some(view) = &mut selection.build_logs
            {
                view.expanded = !view.expanded;
                let expanded = view.expanded;
                selection.update_tools_expansion(ToolsExpansion::Logs, expanded, window);
                cx.notify();
            }
        },
    )
    .aria_label("Full build output")
    .aria_expanded(view.expanded)
    .px_0()
    .py(px(10.))
    .text_size(px(12.))
    .w_full();
    div()
        .flex()
        .flex_col()
        .child(disclosure)
        .when(view.expanded, |pane| {
            let query = view.query.read(cx).value().trim().to_lowercase();
            let filtered_output = view.filtered_output(
                generation,
                text,
                &query,
                view.issues_only,
                palette,
                from_log,
            );
            let count = filtered_output.count();
            let filtered = !query.is_empty() || view.issues_only;
            let count_label = if count == 1 {
                "1 matching line".to_owned()
            } else {
                format!("{count} matching lines")
            };
            pane.child(
                div()
                    .flex()
                    .flex_wrap()
                    .mb(px(12.))
                    .gap(px(6.))
                    .items_center()
                    .text_size(px(12.))
                    .child(
                        Styled::h(Input::new(&view.query), px(36.))
                            .aria_label("Filter build output")
                            .appearance(false)
                            .w(px(180.))
                            .max_w_full()
                            .text_size(px(12.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(palette.form_border))
                            .bg(rgb(palette.surface)),
                    )
                    .child(
                        tool_button(
                            "issues-only",
                            "Issues only",
                            view.issues_only,
                            palette,
                            cx,
                            |library, _, cx| {
                                if let Some(view) = library
                                    .selection
                                    .as_mut()
                                    .and_then(|selection| selection.build_logs.as_mut())
                                {
                                    view.issues_only = !view.issues_only;
                                    cx.notify();
                                }
                            },
                        )
                        .px(px(10.))
                        .py(px(6.))
                        .text_size(px(12.))
                        .border_1()
                        .bg(rgb(if view.issues_only {
                            palette.selection
                        } else {
                            palette.surface
                        }))
                        .border_color(rgb(if view.issues_only {
                            palette.accent
                        } else {
                            palette.input_border
                        }))
                        .aria_toggled(view.issues_only.into()),
                    )
                    .child(
                        tool_button(
                            "wrap-build-output",
                            if view.wrap {
                                "Disable line wrap"
                            } else {
                                "Enable line wrap"
                            },
                            view.wrap,
                            palette,
                            cx,
                            |library, _, cx| {
                                if let Some(view) = library
                                    .selection
                                    .as_mut()
                                    .and_then(|selection| selection.build_logs.as_mut())
                                {
                                    view.wrap = !view.wrap;
                                    cx.notify();
                                }
                            },
                        )
                        .px(px(10.))
                        .py(px(6.))
                        .text_size(px(12.))
                        .border_1()
                        .bg(rgb(palette.surface))
                        .border_color(rgb(palette.input_border))
                        .aria_toggled(view.wrap.into()),
                    )
                    .when(filtered, |controls| {
                        controls.child(div().text_color(rgb(palette.muted)).child(count_label))
                    }),
            )
            .when(filtered && count == 0, |pane| {
                pane.child("No output lines match these filters.")
            })
            .when(!filtered || count > 0, |pane| {
                let log = div()
                    .id("compile-log")
                    .debug_selector(|| "compile-log".to_owned())
                    .p(px(14.))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .rounded(px(6.))
                    .bg(rgb(palette.surface))
                    .font_family(monospace_font())
                    .text_size(px(12.))
                    .line_height(px(LOG_LINE_HEIGHT))
                    .text_color(rgb(palette.text));
                pane.child(if view.wrap {
                    let (joined, highlights) = filtered_output.wrapped_parts(palette);
                    log.overflow_scroll()
                        .child(StyledText::new(joined).with_highlights(highlights))
                        .into_any_element()
                } else {
                    let lines = filtered_output.lines.clone();
                    let viewport_height = (count as f32 * LOG_LINE_HEIGHT)
                        .clamp(LOG_LINE_HEIGHT, LOG_VIEWPORT_MAX_HEIGHT);
                    let list_handle = view.log_scroll.0.borrow().base_handle.clone();
                    // The capped list viewport scrolls independently of the
                    // page, so give it its own scrollbar on the list handle.
                    div()
                        .relative()
                        .child(
                            log.child(
                                uniform_list(
                                    "compile-log-lines",
                                    count,
                                    move |range: Range<usize>, _, _| {
                                        range
                                            .map(|index| {
                                                let line = &lines[index];
                                                let mut item = div()
                                                    .h(px(LOG_LINE_HEIGHT))
                                                    .whitespace_nowrap()
                                                    .child(line.text.clone());
                                                if let Some(level) = line.level {
                                                    item = item.text_color(rgb(diagnostic_color(
                                                        level, palette,
                                                    )));
                                                }
                                                item
                                            })
                                            .collect::<Vec<_>>()
                                    },
                                )
                                .track_scroll(&view.log_scroll)
                                .with_width_from_item(Some(filtered_output.widest_line))
                                .with_horizontal_sizing_behavior(
                                    ListHorizontalSizingBehavior::Unconstrained,
                                )
                                .h(px(viewport_height)),
                            ),
                        )
                        .child(
                            desktop_scrollbar(&list_handle, palette).axis(ScrollbarAxis::Vertical),
                        )
                        .into_any_element()
                })
            })
        })
}

fn diagnostic_color(level: DiagnosticLevel, palette: Palette) -> u32 {
    match level {
        DiagnosticLevel::Error => {
            if palette.canvas == 0x0a0a0a {
                0xfca5a5
            } else {
                0xb91c1c
            }
        }
        DiagnosticLevel::Warning => palette.warning,
    }
}

pub(super) fn tree_has_file(tree: &[ProjectEntry], file: &str) -> bool {
    tree.iter().any(|entry| match &entry.children {
        Some(children) => tree_has_file(children, file),
        None => entry.path == file,
    })
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{WorkspaceTool, initialize_app};
    use gpui::{Modifiers, TestAppContext};
    use gpui_component::Root;
    use refract_native::{Project, create_project, tex::BuildResult};
    use std::{fs, io, path::Path, sync::atomic::AtomicBool};

    const BUILD_LOG: &str = "./chapter.tex:2: Undefined control sequence.\nPackage sample Warning: Retry.\nTranscript written.";

    fn fixture_compile(_: &Path, _: &Project, _: &AtomicBool, _: bool) -> io::Result<BuildResult> {
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(1),
            log: BUILD_LOG.into(),
            pdf: None,
            cancelled: false,
        })
    }

    fn fixture_compile_long(
        _: &Path,
        _: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: (0..100)
                .map(|index| format!("Output line {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
            pdf: None,
            cancelled: false,
        })
    }

    #[gpui::test]
    fn filters_logs_and_jumps_to_the_reported_source_line(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        fs::write(
            projects.join(&project.id).join("chapter.tex"),
            "First line\nSecond line\n",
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
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            })
        });
        cx.run_until_parked();
        let tools = cx.debug_bounds("project-tools").unwrap();
        cx.simulate_click(tools.center(), Modifiers::none());
        let disclosure = cx.debug_bounds("full-build-output").unwrap();
        cx.simulate_click(disclosure.center(), Modifiers::none());
        let issues = cx.debug_bounds("issues-only").unwrap();
        cx.simulate_click(issues.center(), Modifiers::none());
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(WorkspaceTool::Logs));
            let view = selection.build_logs.as_ref().unwrap();
            assert!(view.expanded && view.issues_only);
            let palette = Palette::for_theme(app);
            let generation = selection.build.outcome_generation;
            assert_eq!(
                view.filtered_output(generation, BUILD_LOG, "", true, palette, true)
                    .count(),
                2
            );
            assert_eq!(
                view.filtered_output(generation, BUILD_LOG, "retry", true, palette, true)
                    .count(),
                1
            );
        });
        // Disabling wrap must render the log through the virtualized list.
        let wrap = cx.debug_bounds("wrap-build-output").unwrap();
        cx.simulate_click(wrap.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(!selection.build_logs.as_ref().unwrap().wrap);
        });
        let source = cx.debug_bounds("diagnostic-source").unwrap();
        cx.simulate_click(source.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("chapter.tex"));
            let tab = selection
                .tabs
                .iter()
                .find(|tab| tab.path == "chapter.tex")
                .unwrap();
            assert_eq!(
                tab.editor
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .state
                    .read(app)
                    .cursor_position()
                    .line,
                1
            );
        });
    }

    #[gpui::test]
    fn nowrap_long_log_scrolls_past_the_first_viewport(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile_long);
                view.open_project(project, window, cx);
            })
        });
        cx.run_until_parked();
        let tools = cx.debug_bounds("project-tools").unwrap();
        cx.simulate_click(tools.center(), Modifiers::none());
        let disclosure = cx.debug_bounds("full-build-output").unwrap();
        cx.simulate_click(disclosure.center(), Modifiers::none());
        let wrap = cx.debug_bounds("wrap-build-output").unwrap();
        cx.simulate_click(wrap.center(), Modifiers::none());
        cx.run_until_parked();
        let list_offset = |app: &gpui::App| {
            let view = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build_logs
                .as_ref()
                .unwrap();
            assert!(!view.wrap);
            view.log_scroll.0.borrow().base_handle.offset()
        };
        let before = cx.update(|_, app| list_offset(app));
        let log = cx.debug_bounds("compile-log").unwrap();
        cx.simulate_event(gpui::ScrollEvent {
            position: log.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-300.))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.run_until_parked();
        let after = cx.update(|_, app| list_offset(app));
        assert!(
            after.y < before.y,
            "scrolling the unwrapped log must move the list past its first viewport"
        );
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    const LOG_A: &str = "./chapter.tex:2: Undefined control sequence.\nPackage sample Warning: Retry.\nTranscript written.";
    const LOG_B: &str = "! LaTeX Error: File not found.\nPlain output.";

    fn palette(canvas: u32, warning: u32) -> Palette {
        Palette {
            canvas,
            library: 0,
            sidebar: 0,
            surface: 0,
            text: 0,
            muted: 0,
            sidebar_muted: 0,
            border: 0,
            input_border: 0,
            form_border: 0,
            hover: 0,
            selection: 0,
            message: 0,
            accent: 0,
            accent_hover: 0,
            focus: 0,
            shadow: 0,
            error: 0,
            error_surface: 0,
            warning,
            warning_surface: 0,
            success: 0,
            success_surface: 0,
            card: 0,
            theme_track: 0,
            theme_thumb: 0,
            theme_thumb_border: 0,
            sheet_bg: 0,
            sheet_rim: 0,
            capsule_bg: 0,
        }
    }

    #[test]
    fn cached_diagnostics_and_filtered_output_refresh_on_key_changes() {
        let light = palette(0xfcfcfc, 0xbb4d00);
        let dark = palette(0x0a0a0a, 0xffb900);
        let mut cache = BuildLogCache::default();

        // Diagnostics are parsed once per generation, then reused.
        let first = cache.diagnostics(1, LOG_A, true);
        assert_eq!((first.errors, first.warnings), (1, 1));
        assert_eq!(first.diagnostics.len(), 2);
        assert!(!first.repeated);
        assert!(Rc::ptr_eq(&first, &cache.diagnostics(1, LOG_A, true)));
        let rebuilt = cache.diagnostics(2, LOG_B, true);
        assert!(!Rc::ptr_eq(&first, &rebuilt));
        assert_eq!((rebuilt.errors, rebuilt.warnings), (1, 0));

        // Filtered output is likewise reused until a key component changes.
        let all = cache.filtered_output(2, LOG_B, "", false, light, true);
        assert_eq!(all.count(), 2);
        assert_eq!(all.wrapped_parts(light).0.as_ref(), LOG_B);
        assert!(Rc::ptr_eq(
            &all,
            &cache.filtered_output(2, LOG_B, "", false, light, true)
        ));

        let issues = cache.filtered_output(2, LOG_B, "", true, light, true);
        assert!(!Rc::ptr_eq(&all, &issues));
        assert_eq!(issues.count(), 1);

        let queried = cache.filtered_output(2, LOG_B, "plain", true, light, true);
        assert!(!Rc::ptr_eq(&issues, &queried));
        assert_eq!(queried.count(), 0);

        // A new generation re-reads the (changed) log text.
        let next_build = cache.filtered_output(3, LOG_A, "", true, light, true);
        assert!(!Rc::ptr_eq(&queried, &next_build));
        assert_eq!(next_build.count(), 2);
        assert_eq!(
            next_build.wrapped_parts(light).0.as_ref(),
            "./chapter.tex:2: Undefined control sequence.\nPackage sample Warning: Retry."
        );

        // Fallback text bypasses the cache: queued -> compiling changes the
        // displayed text without a generation bump, and must not serve the
        // stale build log (nor poison the cached entry).
        let compiling = cache.filtered_output(3, "Compiling…", "", false, light, false);
        assert_eq!(compiling.count(), 1);
        assert_eq!(compiling.lines[0].text.as_ref(), "Compiling…");
        assert!(Rc::ptr_eq(
            &next_build,
            &cache.filtered_output(3, LOG_A, "", true, light, true)
        ));
        let pending = cache.diagnostics(3, "Changes pending compilation", false);
        assert_eq!((pending.errors, pending.warnings), (0, 0));

        // Theme changes only the highlight colors, but must not serve stale ones.
        let dark_filtered = cache.filtered_output(3, LOG_A, "", true, dark, true);
        assert!(!Rc::ptr_eq(&next_build, &dark_filtered));
        assert_eq!(
            dark_filtered.wrapped_parts(dark).0,
            next_build.wrapped_parts(light).0
        );
        assert_eq!(
            dark_filtered.wrapped_parts(dark).1[0].1.color,
            Some(rgb(0xfca5a5).into())
        );
        assert_eq!(
            next_build.wrapped_parts(light).1[0].1.color,
            Some(rgb(0xb91c1c).into())
        );
        assert!(Rc::ptr_eq(
            &dark_filtered,
            &cache.filtered_output(3, LOG_A, "", true, dark, true)
        ));
    }

    #[test]
    fn filtered_output_refreshes_when_warning_color_changes_within_light() {
        // A dark-to-light cross-fade serves interpolated warning colors
        // from palettes that are all "not dark": the settled light palette
        // must not inherit the mid-fade highlight color cached under the
        // same generation/query/filter key.
        let mut cache = BuildLogCache::default();
        let fade = palette(0x767676, 0xf8ae00);
        let settled_light = palette(0xfcfcfc, 0xbb4d00);

        let mid_fade = cache.filtered_output(1, LOG_A, "", false, fade, true);
        assert_eq!(
            mid_fade.wrapped_parts(fade).1[1].1.color,
            Some(rgb(0xf8ae00).into())
        );
        let settled = cache.filtered_output(1, LOG_A, "", false, settled_light, true);
        assert!(!Rc::ptr_eq(&mid_fade, &settled));
        assert_eq!(
            settled.wrapped_parts(settled_light).1[1].1.color,
            Some(rgb(0xbb4d00).into())
        );
        assert!(Rc::ptr_eq(
            &settled,
            &cache.filtered_output(1, LOG_A, "", false, settled_light, true)
        ));
    }
}
