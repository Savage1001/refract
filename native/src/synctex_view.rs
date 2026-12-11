use super::{Library, Palette, Selection};
use gpui::{
    Context, Entity, Focusable, KeyDownEvent, Pixels, Task, Window, div, prelude::*, px, rgb,
};
use gpui_component::input::{EditorState, Position, SelectToEndOfLine};
use refract_native::ProjectFilePath;
use refract_native::pdf_raster::text::TextHit;
use refract_native::tex::{
    TexToolchain,
    synctex::{PdfPosition, SourcePosition, forward, reverse},
};
use refract_native::workspace_layout::Pane;
use std::{
    io,
    sync::{Arc, atomic::AtomicBool},
};

pub(super) struct RunningSync {
    pub(super) cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

enum SyncRequest {
    Forward { file: ProjectFilePath, line: u32 },
    Reverse(PdfPosition, Option<TextHit>),
}

pub(super) enum SyncResult {
    Pdf(PdfPosition),
    Source(SourcePosition, Option<TextHit>),
}

impl Library {
    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn hold_test_sync(&mut self, cx: &Context<Self>) {
        self.sync_task = Some(RunningSync {
            cancel: Arc::new(AtomicBool::new(false)),
            _task: cx.background_executor().spawn(async {}),
        });
    }

    pub(super) fn show_in_pdf_button(
        &self,
        selection: &Selection,
        padding: Pixels,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let enabled = cfg!(any(windows, target_os = "linux", target_os = "macos"))
            && self.active_editor().is_some()
            && selection.build.pdf().is_some()
            && self.sync_task.is_none();
        div()
            .id("show-in-pdf")
            .rounded_md()
            .flex()
            .items_center()
            .min_h(px(29.))
            .px(padding)
            .py_1()
            .child("Show in PDF")
            .when(!enabled, |button| button.opacity(0.45))
            .when(enabled, |button| {
                button
                    .tab_index(5)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(palette.selection)))
                    .focus(move |style| style.bg(rgb(palette.selection)))
                    .on_click(
                        cx.listener(|library, _, window, cx| {
                            library.show_source_in_pdf(window, cx)
                        }),
                    )
                    .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                            library.show_source_in_pdf(window, cx);
                        }
                    }))
            })
    }

    pub(super) fn show_source_in_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(file) = &selection.file else {
            return;
        };
        let Some(Ok(editor)) = selection
            .tabs
            .iter()
            .find(|tab| tab.path == file)
            .and_then(|tab| tab.editor.as_ref())
        else {
            return;
        };
        let line = editor
            .state
            .read(cx)
            .cursor_position()
            .line
            .saturating_add(1);
        self.start_synctex(
            SyncRequest::Forward {
                file: file.clone(),
                line,
            },
            window,
            cx,
        );
    }

    pub(super) fn reverse_pdf_at(
        &mut self,
        position: PdfPosition,
        word: Option<TextHit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_synctex(SyncRequest::Reverse(position, word), window, cx);
    }

    fn start_synctex(&mut self, request: SyncRequest, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_task.is_some() || self.build_task.is_some() {
            return;
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.build.pdf().is_none() {
            return;
        }
        selection.build.sync_error = None;
        let expected_source = match &request {
            SyncRequest::Forward { file, .. } => Some(file.clone()),
            SyncRequest::Reverse(..) => None,
        };
        let project = selection.project.clone();
        let sequence = self.project_open_sequence;
        let projects = self.projects_dir.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let job_cancel = cancel.clone();
        let query = cx.background_executor().spawn(async move {
            let tools = TexToolchain::discover()?;
            match request {
                SyncRequest::Forward { file, line } => {
                    forward(&projects, &project, &tools, &file, line, &job_cancel)
                        .map(SyncResult::Pdf)
                }
                SyncRequest::Reverse(position, word) => {
                    reverse(&projects, &project, &tools, position, &job_cancel)
                        .map(|position| SyncResult::Source(position, word))
                }
            }
        });
        let task = cx.spawn_in(window, async move |library, cx| {
            let result = query.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.sync_task = None;
                library.apply_synctex_result(result, sequence, expected_source, window, cx);
                library.resume_navigation(window, cx);
                cx.notify();
            });
        });
        self.sync_task = Some(RunningSync {
            cancel,
            _task: task,
        });
        cx.notify();
    }

    pub(super) fn apply_synctex_result(
        &mut self,
        result: io::Result<SyncResult>,
        sequence: u64,
        expected_source: Option<ProjectFilePath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.is_active_tab();
        let navigation_pending = self.has_pending_navigation();
        if let Some(selection) = &mut self.selection
            && self.project_open_sequence == sequence
            && selection.build.pdf().is_some()
            && !navigation_pending
            && expected_source
                .as_ref()
                .is_none_or(|file| selection.file.as_ref() == Some(file))
        {
            match result {
                Ok(SyncResult::Pdf(position)) => {
                    selection.build.preview.update(cx, |preview, cx| {
                        preview.jump_to(position);
                        cx.notify();
                    });
                    selection.build.pending_sync_reveal = !active;
                    if active {
                        self.reveal_workspace_pane(Pane::Preview, window, cx);
                        self.request_pdf_frame(window, cx);
                    }
                }
                Ok(SyncResult::Source(position, word)) => {
                    self.jump_to_source(position, word, window, cx)
                }
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    let action = if expected_source.is_some() {
                        "find source in PDF"
                    } else {
                        "find PDF source"
                    };
                    selection.build.sync_error = Some(format!("Couldn’t {action}. {error}"));
                }
                Err(_) => {}
            }
        }
    }

    pub(super) fn jump_to_source_position(
        &mut self,
        position: SourcePosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_source(position, None, window, cx);
    }

    fn jump_to_source(
        &mut self,
        position: SourcePosition,
        word: Option<TextHit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.is_active_tab();
        if active {
            self.reveal_workspace_pane(Pane::Editor, window, cx);
        }
        let Ok(path) = ProjectFilePath::new(&position.file) else {
            if let Some(selection) = &mut self.selection {
                selection.pending_source_jump = Some((position, word));
            }
            return;
        };
        self.open_file(path.clone(), window, cx);
        let Some(selection) = &mut self.selection else {
            return;
        };
        if active
            && let Some(Ok(editor)) = selection
                .tabs
                .iter()
                .find(|tab| tab.path == path)
                .and_then(|tab| tab.editor.as_ref())
        {
            Self::select_source_line(&editor.state, position.line, word.as_ref(), window, cx);
        } else {
            selection.pending_source_jump = Some((position, word));
        }
    }

    pub(super) fn select_source_line(
        editor: &Entity<EditorState>,
        line: u32,
        word: Option<&TextHit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(line) = line.checked_sub(1) else {
            return;
        };
        let text = editor.read(cx).value();
        let mut lines = text.split('\n');
        let mut offset = 0;
        for previous in lines.by_ref().take(line as usize) {
            offset += previous.len() + 1;
        }
        let Some(source) = lines.next() else {
            return;
        };
        if let Some(range) = word.and_then(|word| word.source_range(source)) {
            editor.update(cx, |editor, cx| {
                editor.set_selected_range(offset + range.start..offset + range.end, cx);
                editor.focus(window, cx);
            });
            return;
        }
        let focus = editor.read(cx).focus_handle(cx);
        editor.update(cx, |editor, cx| {
            editor.set_cursor_position(Position::new(line, 0), window, cx);
            editor.focus(window, cx);
        });
        window.defer(cx, move |window, app| {
            if focus.is_focused(window) {
                // A source jump can open a tab whose input is absent from the current frame.
                window.draw(app).clear(app);
                focus.dispatch_action(&SelectToEndOfLine, window, app);
            }
        });
    }
}
