//! Fixtures for tests that exercise a single Library without project tabs.
use crate::Library;
use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};
use gpui_component::Root;
use std::path::PathBuf;

/// Call after initializing the app and configuring motion or other test state.
/// The caller owns the temporary profile for the lifetime of the window.
pub(crate) fn mount_library(
    cx: &mut TestAppContext,
    projects: PathBuf,
) -> (Entity<Library>, &mut VisualTestContext) {
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    (library.unwrap(), cx)
}
