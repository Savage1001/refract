use super::{Library, Palette, RestoreKind, Selection, ToolsExpansion, monospace_font};
use gpui::{
    AnyElement, Context, ElementId, FontWeight, KeyDownEvent, ListAlignment, ListState,
    PathBuilder, SharedString, Task, Window, canvas, div, list, point, prelude::*, px, rgb,
};
use refract_native::versions::{
    ComparisonSide, Difference, DifferenceLines, Version, compare_lines, compare_project,
};
use std::{collections::HashMap, io, rc::Rc};

pub(super) struct Comparison {
    pub(super) changes: Option<io::Result<Vec<Difference>>>,
    pub(super) files: HashMap<usize, ComparedFile>,
    _task: Task<()>,
}

pub(super) struct ComparedFile {
    pub(super) lines: Option<io::Result<ComparisonView>>,
    changed_only: bool,
    wrap_lines: bool,
    _task: Task<()>,
}

pub(super) struct ComparisonView {
    previous: Option<LineList>,
    pub(super) current: Option<LineList>,
    skipped_alignment: bool,
}

pub(super) struct LineList {
    pub(super) content: Rc<ComparisonSide>,
    state: ListState,
    unwrapped_width: f32,
}

impl LineList {
    fn new(side: ComparisonSide) -> Self {
        let unwrapped_width = side
            .lines
            .iter()
            .map(|line| line.text.chars().count() + 3 * line.text.matches('\t').count())
            .max()
            .unwrap_or_default() as f32
            * 8.
            + 16.;
        Self {
            state: ListState::new(side.changed_indices.len(), ListAlignment::Top, px(150.)),
            content: Rc::new(side),
            unwrapped_width,
        }
    }

    fn reset(&self, changed_only: bool) {
        self.state.reset(if changed_only {
            self.content.changed_indices.len()
        } else {
            self.content.lines.len()
        });
    }
}

impl Library {
    fn toggle_comparison(&mut self, version_id: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.comparisons.remove(version_id).is_some() {
            if selection.comparisons.is_empty() {
                selection.update_tools_expansion(ToolsExpansion::Comparison, false, window);
            }
            cx.notify();
            return;
        }
        let root = self.projects_dir.clone();
        let project = selection.project.clone();
        let id = version_id.to_owned();
        let view_id = id.clone();
        let load = cx
            .background_executor()
            .spawn(async move { compare_project(&root, &project, &id) });
        let task = cx.spawn(async move |library, cx| {
            let changes = load.await;
            let _ = library.update(cx, |library, cx| {
                if let Some(comparison) = library
                    .selection
                    .as_mut()
                    .and_then(|selection| selection.comparisons.get_mut(&view_id))
                {
                    comparison.changes = Some(changes);
                    cx.notify();
                }
            });
        });
        selection.comparisons.insert(
            version_id.to_owned(),
            Comparison {
                changes: None,
                files: HashMap::new(),
                _task: task,
            },
        );
        selection.update_tools_expansion(ToolsExpansion::Comparison, true, window);
        cx.notify();
    }

    fn toggle_compared_file(&mut self, version_id: &str, index: usize, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let Some(comparison) = selection.comparisons.get_mut(version_id) else {
            return;
        };
        if comparison.files.remove(&index).is_some() {
            cx.notify();
            return;
        }
        let Some(difference) = comparison
            .changes
            .as_ref()
            .and_then(|changes| changes.as_ref().ok())
            .and_then(|changes| changes.get(index))
            .cloned()
        else {
            return;
        };
        let root = self.projects_dir.clone();
        let project = selection.project.clone();
        let version_id = version_id.to_owned();
        let view_id = version_id.clone();
        let load = cx
            .background_executor()
            .spawn(async move { compare_lines(&root, &project, &version_id, &difference) });
        let task = cx.spawn(async move |library, cx| {
            let content = load.await;
            let _ = library.update(cx, |library, cx| {
                let Some(file) = library.selection.as_mut().and_then(|selection| {
                    selection
                        .comparisons
                        .get_mut(&view_id)?
                        .files
                        .get_mut(&index)
                }) else {
                    return;
                };
                file.lines = Some(content.map(
                    |DifferenceLines {
                         previous,
                         current,
                         skipped_alignment,
                     }| ComparisonView {
                        previous: previous.map(LineList::new),
                        current: current.map(LineList::new),
                        skipped_alignment,
                    },
                ));
                cx.notify();
            });
        });
        comparison.files.insert(
            index,
            ComparedFile {
                lines: None,
                changed_only: true,
                wrap_lines: true,
                _task: task,
            },
        );
        cx.notify();
    }

    fn comparison_setting(
        &mut self,
        version_id: &str,
        index: usize,
        setting: ComparisonSetting,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self.selection.as_mut().and_then(|selection| {
            selection
                .comparisons
                .get_mut(version_id)?
                .files
                .get_mut(&index)
        }) else {
            return;
        };
        match setting {
            ComparisonSetting::ChangedLines => file.changed_only = !file.changed_only,
            ComparisonSetting::Wrap => file.wrap_lines = !file.wrap_lines,
        }
        if let Some(Ok(lines)) = &file.lines {
            for side in [&lines.previous, &lines.current].into_iter().flatten() {
                side.reset(file.changed_only);
            }
        }
        cx.notify();
    }

    pub(super) fn version_row(
        &self,
        version: &Version,
        number: usize,
        comparison: Option<&Comparison>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let timestamp = chrono::DateTime::parse_from_rfc3339(&version.created)
            .map(|date| {
                date.with_timezone(&chrono::Local)
                    .format("%-m/%-d/%Y, %-I:%M:%S %p")
                    .to_string()
            })
            .unwrap_or_else(|_| version.created.clone());
        let files = version.files.len();
        let unit = if files == 1 { "file" } else { "files" };
        let version_id = version.id.clone();
        let restore_button = |id: &'static str, label: &'static str, enabled, kind| {
            if enabled {
                let restore_id = version.id.clone();
                comparison_button(id, label, palette, cx, move |library, window, cx| {
                    library.request_version_restore(&restore_id, kind, window, cx)
                })
                .border_1()
                .border_color(rgb(palette.input_border))
                .into_any_element()
            } else {
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_size(px(12.))
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(palette.input_border))
                    .opacity(0.45)
                    .child(label)
                    .into_any_element()
            }
        };
        div()
            .id(SharedString::from(format!("version/{}", version.id)))
            .border_b_1()
            .border_color(rgb(palette.border))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.))
                    .py(px(16.))
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .child(format!("v{number} · {timestamp} · {files} {unit}")),
                    )
                    .child(div().flex().flex_wrap().gap(px(6.)).children([
                        restore_button(
                            "restore-file",
                            "Restore file",
                            self.file_to_restore(version, cx).is_some(),
                            RestoreKind::File,
                        ),
                        restore_button(
                            "restore-project",
                            "Restore project",
                            self.can_restore_project(cx),
                            RestoreKind::Project,
                        ),
                    ])),
            )
            .child(
                comparison_disclosure(
                    comparison_button(
                        "compare",
                        "Compare with current",
                        palette,
                        cx,
                        move |library, window, cx| {
                            library.toggle_comparison(&version_id, window, cx);
                        },
                    ),
                    comparison.is_some(),
                    palette,
                )
                .my(px(12.))
                .debug_selector(|| format!("compare-version-{}", version.sequence)),
            )
            .when_some(comparison, |row, comparison| {
                row.child(self.comparison_entries(version, comparison, palette, cx))
            })
    }

    fn comparison_entries(
        &self,
        version: &Version,
        comparison: &Comparison,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let rows = div().flex().flex_col().gap_1().py_1();
        match &comparison.changes {
            None => rows.child("Loading changes…"),
            Some(Err(error)) => rows.child(format!("Couldn’t compare: {error}")),
            Some(Ok(changes)) if changes.is_empty() => rows.child("No file changes"),
            Some(Ok(changes)) => {
                let description = if changes.len() == 1 {
                    "1 file differs from the current project.".into()
                } else {
                    format!("{} files differ from the current project.", changes.len())
                };
                rows.child(div().m(px(8.)).text_size(px(12.)).child(description))
                    .children(changes.iter().enumerate().map(|(index, difference)| {
                        let file = comparison.files.get(&index);
                        let label = format!("{}: {}", difference.kind.label(), difference.name);
                        let version_id = version.id.clone();
                        div()
                            .id(("difference", index))
                            .p(px(8.))
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(palette.border))
                            .bg(rgb(palette.surface))
                            .child(
                                comparison_disclosure(
                                    comparison_button(
                                        "select-file",
                                        label,
                                        palette,
                                        cx,
                                        move |library, _, cx| {
                                            library.toggle_compared_file(&version_id, index, cx);
                                        },
                                    ),
                                    file.is_some(),
                                    palette,
                                )
                                .debug_selector(|| {
                                    format!("compared-file-{}-{index}", version.sequence)
                                }),
                            )
                            .when_some(file, |row, file| {
                                row.child(self.compared_lines(
                                    &version.id,
                                    index,
                                    file,
                                    palette,
                                    cx,
                                ))
                            })
                    }))
            }
        }
    }

    fn compared_lines(
        &self,
        version_id: &str,
        index: usize,
        file: &ComparedFile,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pane = div().p_2().flex().flex_col().gap_2();
        match &file.lines {
            None => pane.child("Loading file…"),
            Some(Err(error)) => pane.child(format!("Couldn’t open version text: {error}")),
            Some(Ok(lines)) => {
                let side_by_side = self
                    .selection
                    .as_ref()
                    .is_some_and(Selection::expanded_tools);
                let filter_version = version_id.to_owned();
                let wrap_version = version_id.to_owned();
                let hint = if lines.skipped_alignment {
                    "File is too large for line alignment; all lines are highlighted."
                } else {
                    "Highlighted lines show changes between the version and the current file."
                };
                pane.child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(palette.muted))
                        .child(hint),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(
                            comparison_button(
                                "filter",
                                if file.changed_only {
                                    "Show all lines"
                                } else {
                                    "Show only differing lines"
                                },
                                palette,
                                cx,
                                move |library, _, cx| {
                                    library.comparison_setting(
                                        &filter_version,
                                        index,
                                        ComparisonSetting::ChangedLines,
                                        cx,
                                    );
                                },
                            )
                            .aria_toggled(file.changed_only.into()),
                        )
                        .child(
                            comparison_button(
                                "wrap",
                                if file.wrap_lines {
                                    "Unwrap lines"
                                } else {
                                    "Wrap lines"
                                },
                                palette,
                                cx,
                                move |library, _, cx| {
                                    library.comparison_setting(
                                        &wrap_version,
                                        index,
                                        ComparisonSetting::Wrap,
                                        cx,
                                    );
                                },
                            )
                            .aria_toggled(file.wrap_lines.into()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .when(side_by_side, |columns| columns.gap(px(16.)))
                        .when(!side_by_side, |columns| columns.flex_col())
                        .child(line_column(
                            "Version",
                            lines.previous.as_ref(),
                            file,
                            palette,
                        ))
                        .child(line_column(
                            "Current",
                            lines.current.as_ref(),
                            file,
                            palette,
                        )),
                )
            }
        }
    }
}

enum ComparisonSetting {
    ChangedLines,
    Wrap,
}

fn comparison_button<F>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    palette: Palette,
    cx: &Context<Library>,
    action: F,
) -> gpui::Stateful<gpui::Div>
where
    F: Fn(&mut Library, &mut Window, &mut Context<Library>) + Clone + 'static,
{
    let by_key = action.clone();
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .tab_index(3)
        .cursor_pointer()
        .rounded_md()
        .px(px(10.))
        .py(px(6.))
        .text_size(px(12.))
        .hover(move |style| style.bg(rgb(palette.hover)))
        .focus(move |style| style.text_color(rgb(palette.focus)))
        .child(label)
        .on_click(cx.listener(move |library, _, window, cx| action(library, window, cx)))
        .on_key_down(
            cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    by_key(library, window, cx);
                }
            }),
        )
}

fn comparison_disclosure(
    button: gpui::Stateful<gpui::Div>,
    expanded: bool,
    palette: Palette,
) -> gpui::Stateful<gpui::Div> {
    button
        .aria_expanded(expanded)
        .relative()
        .pl(px(21.))
        .pr(px(8.))
        .py(px(8.))
        .line_height(px(18.))
        .rounded(px(5.))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let (second, third) = if expanded {
                        (point(px(8.), px(0.)), point(px(4.), px(7.)))
                    } else {
                        (point(px(7.), px(4.)), point(px(0.), px(8.)))
                    };
                    let mut marker = PathBuilder::fill();
                    marker.move_to(bounds.origin);
                    marker.line_to(bounds.origin + second);
                    marker.line_to(bounds.origin + third);
                    marker.close();
                    if let Ok(path) = marker.build() {
                        window.paint_path(path, rgb(palette.text));
                    }
                },
            )
            .absolute()
            .top(px(13.))
            .left(px(8.))
            .size(px(8.)),
        )
}

fn line_column(
    label: &'static str,
    side: Option<&LineList>,
    file: &ComparedFile,
    palette: Palette,
) -> impl IntoElement {
    let column = div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .child(label),
        );
    let (changed_surface, changed_border) = if label == "Version" {
        (palette.error_surface, palette.error)
    } else if palette.canvas == 0x0a0a0a {
        (0x28483a, 0xb7e9ca)
    } else {
        (0xe4f2e9, 0x28674a)
    };
    let content: AnyElement = match side {
        None => div()
            .child("Not present, binary, or too large to display")
            .into_any_element(),
        Some(side) if file.changed_only && side.content.changed_indices.is_empty() => {
            div().child("No differing lines").into_any_element()
        }
        Some(side) => {
            let rows = side.content.clone();
            let changed_only = file.changed_only;
            let wrap_lines = file.wrap_lines;
            let body = list(side.state.clone(), move |index, _, _| {
                let line = &rows.lines[if changed_only {
                    rows.changed_indices[index]
                } else {
                    index
                }];
                let text = line
                    .text
                    .strip_suffix('\r')
                    .unwrap_or(&line.text)
                    .replace('\t', "    ");
                div()
                    .px_1()
                    .text_size(px(12.))
                    .line_height(px(20.4))
                    .min_h(px(20.))
                    .font_family(monospace_font())
                    .when(!wrap_lines, |row| row.whitespace_nowrap())
                    .when(line.changed, |row| {
                        row.bg(rgb(changed_surface))
                            .border_l(px(3.))
                            .border_color(rgb(changed_border))
                    })
                    .child(if text.is_empty() { " ".into() } else { text })
                    .into_any_element()
            })
            .h(px(170.))
            .w_full()
            .when(!wrap_lines, |list| list.min_w(px(side.unwrapped_width)));
            div()
                .id(label)
                .w_full()
                .rounded(px(5.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(palette.surface))
                .p(px(10.))
                .overflow_x_scroll()
                .child(body)
                .into_any_element()
        }
    };
    column.child(content)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use gpui_component::Root;
    use refract_native::{create_project, versions::snapshot_project};
    use std::fs;

    #[gpui::test]
    fn keeps_version_and_file_disclosures_independent(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let project = create_project(profile.path(), "Paper").unwrap();
        let folder = profile.path().join(&project.id);
        let write_files = |source, notes| {
            fs::write(folder.join("main.tex"), source).unwrap();
            fs::write(folder.join("notes.tex"), notes).unwrap();
        };
        write_files("first source", "first notes");
        let first = snapshot_project(profile.path(), &project).unwrap();
        write_files("next source", "next notes");
        let second = snapshot_project(profile.path(), &project).unwrap();
        write_files("current source", "current notes");

        cx.update(crate::initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().to_path_buf(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project, window, cx);
                view.select_workspace_tool(crate::WorkspaceTool::Versions, window, cx);
                view.toggle_comparison(&first.id, window, cx);
                assert!(!view.selection.as_ref().unwrap().expanded_tools());
            });
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(!view.selection.as_ref().unwrap().expanded_tools());
                view.toggle_comparison(&second.id, window, cx);
                assert!(view.selection.as_ref().unwrap().expanded_tools());
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.toggle_compared_file(&first.id, 0, cx);
                view.toggle_compared_file(&first.id, 1, cx);
                view.toggle_compared_file(&second.id, 0, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.comparison_setting(&first.id, 0, ComparisonSetting::Wrap, cx);
                let comparisons = &view.selection.as_ref().unwrap().comparisons;
                assert!(!comparisons[&first.id].files[&0].wrap_lines);
                assert!(comparisons[&first.id].files[&1].wrap_lines);
                assert!(comparisons[&second.id].files[&0].wrap_lines);
                for (id, expected) in [(&first.id, "first source"), (&second.id, "next source")] {
                    let lines = comparisons[id].files[&0]
                        .lines
                        .as_ref()
                        .unwrap()
                        .as_ref()
                        .unwrap();
                    assert_eq!(
                        lines.previous.as_ref().unwrap().content.lines[0].text,
                        expected
                    );
                }
                view.toggle_compared_file(&first.id, 0, cx);
                view.toggle_comparison(&second.id, window, cx);
                let selection = view.selection.as_ref().unwrap();
                assert_eq!(selection.comparisons.len(), 1);
                assert!(selection.comparisons[&first.id].files.contains_key(&1));
                assert!(selection.expanded_tools());
                view.toggle_comparison(&first.id, window, cx);
                assert!(!view.selection.as_ref().unwrap().expanded_tools());
            });
        });
    }
}
