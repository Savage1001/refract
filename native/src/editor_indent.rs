use super::editor_find_view::{replace_editor_bytes, selected_bytes};
use gpui::{Action, App, Entity, EntityInputHandler, Focusable, Window};
use gpui_component::input::{
    EditorState, RopeExt, SelectToEnd, SelectToEndOfLine, SelectToStart, SelectToStartOfLine,
};
use std::ops::Range;

const INDENT: &str = "  ";

pub(super) fn indent(
    editor: &Entity<EditorState>,
    outdent: bool,
    window: &mut Window,
    app: &mut App,
) {
    if editor.update(app, |editor, cx| {
        editor.marked_text_range(window, cx).is_some()
    }) {
        return;
    }
    let selection = selected_bytes(editor, window, app);
    if selection.is_empty() && !outdent {
        replace_editor_bytes(editor, selection, INDENT, window, app);
        return;
    }

    let input = editor.read(app);
    let backward = !selection.is_empty() && input.cursor() == selection.start;
    let text = input.text();
    let start = text.line_start_offset(text.offset_to_point(selection.start).row);
    let line = text.offset_to_point(selection.end);
    let end_line = if !selection.is_empty() && line.column == 0 {
        line.row.saturating_sub(1)
    } else {
        line.row
    };
    let end = text.line_end_offset(end_line);
    let original = text.slice(start..end).to_string();
    let Some((replacement, mapped)) = reindent_lines(&original, start, selection, outdent) else {
        return;
    };
    replace_editor_bytes(editor, start..end, &replacement, window, app);
    let (anchor, caret) = if backward {
        (mapped.end, mapped.start)
    } else {
        (mapped.start, mapped.end)
    };
    restore_selection(editor, anchor, caret, window, app);
}

fn reindent_lines(
    original: &str,
    start: usize,
    selection: Range<usize>,
    outdent: bool,
) -> Option<(String, Range<usize>)> {
    let mut offset = start;
    let mut mapped = selection.clone();
    let mut replacement = String::with_capacity(original.len());
    for (index, line) in original.split('\n').enumerate() {
        if index > 0 {
            replacement.push('\n');
        }
        let (removed, added) = if outdent {
            let removed = if line.starts_with('\t') {
                1
            } else {
                line.bytes()
                    .take(INDENT.len())
                    .take_while(|&byte| byte == b' ')
                    .count()
            };
            (removed, "")
        } else {
            (0, INDENT)
        };
        for (original, mapped) in [
            (selection.start, &mut mapped.start),
            (selection.end, &mut mapped.end),
        ] {
            if original >= offset {
                *mapped = *mapped - removed.min(original - offset) + added.len();
            }
        }
        replacement.push_str(added);
        replacement.push_str(&line[removed..]);
        offset += line.len() + 1;
    }
    (replacement != original).then_some((replacement, mapped))
}

fn restore_selection(
    editor: &Entity<EditorState>,
    anchor: usize,
    caret: usize,
    window: &mut Window,
    app: &mut App,
) {
    let focus = editor.read(app).focus_handle(app);
    editor.update(app, |editor, cx| {
        let position = editor.text().offset_to_position(anchor);
        editor.set_cursor_position(position, window, cx);
    });
    if anchor == caret {
        return;
    }
    // The input component exposes its single-character actions through the registry.
    let backward = caret < anchor;
    let (step, line, document): (_, &dyn Action, &dyn Action) = if backward {
        ("ui::SelectLeft", &SelectToStartOfLine, &SelectToStart)
    } else {
        ("ui::SelectRight", &SelectToEndOfLine, &SelectToEnd)
    };
    let text = editor.read(app).text().clone();
    if caret == 0 || caret == text.len() {
        focus.dispatch_action(document, window, app);
        return;
    }
    let step = app.build_action(step, None).expect("GPUI selection action");
    let mut cursor = anchor;
    while cursor != caret {
        let row = text.offset_to_point(cursor).row;
        let boundary = if backward {
            text.line_start_offset(row)
        } else {
            text.line_end_offset(row)
        };
        let can_jump = if backward {
            caret <= boundary && boundary < cursor
        } else {
            cursor < boundary && boundary <= caret
        };
        let action = if can_jump { line } else { step.as_ref() };
        focus.dispatch_action(action, window, app);
        let next = editor.read(app).cursor();
        if next == cursor || (next > caret && cursor < caret) || (next < caret && cursor > caret) {
            break;
        }
        cursor = next;
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Library, Root, initialize_app};
    use gpui::{AppContext, TestAppContext};
    use gpui_component::input::Position;
    use refract_native::create_project;
    use std::{fs, time::Duration};

    #[gpui::test]
    fn indents_selected_lines_and_preserves_direction_and_undo(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Indentation").unwrap();
        let file = projects.join(&project.id).join("main.tex");
        let original = "one\n two\n\tthree\nfour";
        let indented = "  one\n   two\n\tthree\nfour";
        fs::write(&file, original).unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        let editor = cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |input, cx| {
                input.set_cursor_position(Position::new(2, 0), window, cx);
            });
            editor
        });
        cx.simulate_keystrokes(&["shift-left"; 9].join(" "));
        cx.update(|window, app| {
            assert_eq!(selected_bytes(&editor, window, app), 0..9);
            assert_eq!(editor.read(app).cursor(), 0);
        });
        cx.simulate_keystrokes("tab");
        cx.update(|window, app| {
            assert_eq!(editor.read(app).value().as_ref(), indented);
            assert_eq!(selected_bytes(&editor, window, app), 2..13);
            assert_eq!(editor.read(app).cursor(), 2);
        });
        let undo = if cfg!(target_os = "macos") {
            "cmd-z"
        } else {
            "ctrl-z"
        };
        cx.simulate_keystrokes(undo);
        cx.update(|window, app| {
            assert_eq!(editor.read(app).value().as_ref(), original);
            editor.update(app, |input, cx| {
                input.set_cursor_position(Position::new(2, 0), window, cx);
            });
        });
        cx.simulate_keystrokes(&["shift-left"; 9].join(" "));
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("shift-tab");
        cx.update(|window, app| {
            assert_eq!(editor.read(app).value().as_ref(), original);
            assert_eq!(selected_bytes(&editor, window, app), 0..9);
            assert_eq!(editor.read(app).cursor(), 0);
        });
        cx.simulate_keystrokes(undo);
        cx.update(|_, app| assert_eq!(editor.read(app).value().as_ref(), indented));
        cx.simulate_keystrokes(undo);
        cx.update(|window, app| {
            assert_eq!(editor.read(app).value().as_ref(), original);
            editor.update(app, |input, cx| {
                input.set_cursor_position(Position::new(2, 1), window, cx);
            });
        });
        cx.simulate_keystrokes("shift-tab");
        cx.update(|window, app| {
            assert_eq!(editor.read(app).value().as_ref(), "one\n two\nthree\nfour");
            assert_eq!(editor.read(app).cursor_position(), Position::new(2, 0));
            editor.update(app, |input, cx| {
                input.set_cursor_position(Position::new(3, 2), window, cx);
            });
        });
        cx.simulate_keystrokes("tab");
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            "one\n two\nthree\nfo  ur"
        );
    }
}
