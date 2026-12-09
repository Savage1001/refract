use crate::EditorDocument;
use gpui::{App, Entity};
use gpui_component::input::EditorState;
use refract_native::ProjectFilePath;
use std::collections::VecDeque;

const MAX_VIEWS: usize = 32;
const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct EditorViews {
    recent: VecDeque<EditorView>,
}

struct EditorView {
    project: String,
    file: ProjectFilePath,
    state: Entity<EditorState>,
    bytes: usize,
    hash: [u8; 32],
}

/// BLAKE3 digest and byte length of a saved source text.
pub(super) fn source_digest(source: &str) -> ([u8; 32], usize) {
    (*blake3::hash(source.as_bytes()).as_bytes(), source.len())
}

impl EditorViews {
    pub(super) fn remember(
        &mut self,
        project: &str,
        file: ProjectFilePath,
        editor: EditorDocument,
        cx: &App,
    ) {
        self.recent
            .retain(|view| view.project != project || view.file != file);
        let bytes = editor.state.read(cx).text().len();
        if bytes > MAX_SOURCE_BYTES
            || editor.revision != editor.saved_revision
            || bytes != editor.saved_len
        {
            return;
        }

        // Keep GPUI's selection direction and both scroll offsets with the editor state.
        // Keep the state without the document's extra source copy or write subscriptions.
        let mut total = bytes + self.recent.iter().map(|view| view.bytes).sum::<usize>();
        while (total > MAX_SOURCE_BYTES || self.recent.len() >= MAX_VIEWS)
            && let Some(oldest) = self.recent.pop_front()
        {
            total -= oldest.bytes;
        }
        self.recent.push_back(EditorView {
            project: project.to_owned(),
            file,
            state: editor.state,
            bytes,
            hash: editor.saved_hash,
        });
    }

    pub(super) fn restore(
        &mut self,
        project: &str,
        file: &ProjectFilePath,
        hash: [u8; 32],
        bytes: usize,
    ) -> Option<Entity<EditorState>> {
        let index = self
            .recent
            .iter()
            .position(|view| view.project == project && view.file == file)?;
        let view = self.recent.remove(index)?;
        // Always read the current file first. A restore or external edit may have replaced it.
        (view.bytes == bytes && view.hash == hash).then_some(view.state)
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{AppContext, Context, IntoElement, Render, TestAppContext, Window, div};
    use std::{cell::RefCell, rc::Rc};

    struct EmptyView;

    impl Render for EmptyView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui::test]
    fn restore_rejects_a_same_length_external_edit(cx: &mut TestAppContext) {
        cx.update(crate::initialize_app);
        let states = Rc::new(RefCell::new(Vec::new()));
        let created = states.clone();
        cx.add_window_view(|window, cx| {
            for _ in 0..2 {
                created
                    .borrow_mut()
                    .push(cx.new(|cx| EditorState::new(window, cx).default_value("original\n")));
            }
            EmptyView
        });
        let states = states.borrow();
        let file = ProjectFilePath::new("main.tex").unwrap();
        let (hash, len) = source_digest("original\n");

        let mut views = EditorViews::default();
        views.recent.push_back(EditorView {
            project: "project".into(),
            file: file.clone(),
            state: states[0].clone(),
            bytes: len,
            hash,
        });
        let (tampered_hash, tampered_len) = source_digest("tampered\n");
        assert!(
            views
                .restore("project", &file, tampered_hash, tampered_len)
                .is_none()
        );

        views.recent.push_back(EditorView {
            project: "project".into(),
            file: file.clone(),
            state: states[1].clone(),
            bytes: len,
            hash,
        });
        let restored = views
            .restore("project", &file, hash, len)
            .expect("unchanged source");
        assert_eq!(restored.entity_id(), states[1].entity_id());
    }
}
