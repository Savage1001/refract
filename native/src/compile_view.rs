use super::pdf_view::PdfViewport;
use super::{
    Library, Navigation, Palette, Selection, WriteLane, build_log_view::tree_has_file,
    monospace_font, workspace_motion::layout_progress, workspace_tools::tool_button,
};
use gpui::{
    App, ClickEvent, Context, Entity, FontWeight, KeyDownEvent, StyleRefinement, Task,
    TimedTransformation, Transformation, Window, div, prelude::*, px, rgb, svg,
};
use gpui_component::{WindowExt, tooltip::Tooltip};
use refract_native::tex::diagnostics::diagnostic_source;
use refract_native::tex::{BuildResult, LatexEngine};
#[cfg(not(all(test, feature = "ui-tests")))]
use refract_native::tex::{TexToolchain, compile_project_with_preview};
#[cfg(all(test, feature = "ui-tests"))]
use refract_native::{Project, tex::retain_compiled_pdf};
use std::{
    cell::Cell,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(all(test, feature = "ui-tests"))]
pub(super) type Compiler = fn(&Path, &Project, &AtomicBool, bool) -> io::Result<BuildResult>;

#[cfg(all(test, feature = "ui-tests"))]
pub(super) type PreviewCompiler = fn(
    &Path,
    &Project,
    &[(String, Arc<str>)],
    &AtomicBool,
) -> io::Result<Option<refract_native::tex::RetainedPdf>>;

pub(super) struct RunningBuild {
    cancel: Arc<AtomicBool>,
    finished: async_channel::Receiver<()>,
    _task: Task<()>,
    show_banner: bool,
    _banner_delay: Task<()>,
}

type PreviewCompletion = (
    io::Result<Option<refract_native::tex::RetainedPdf>>,
    Option<super::pdf_view::PreparedDelta>,
);

pub(super) struct RunningPreview {
    started: Instant,
    revision: u64,
    cancel: Arc<AtomicBool>,
    finished: async_channel::Receiver<()>,
    pending_cancel: Option<Task<()>>,
    _task: Task<()>,
}

const MAX_CONCURRENT_PREVIEWS: usize = 2;

fn is_newer_revision(revision: u64, baseline: u64) -> bool {
    revision != baseline && revision.wrapping_sub(baseline) < (1u64 << 63)
}

impl RunningPreview {
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for RunningPreview {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Default)]
struct CompileBanner {
    visible: bool,
    slide: Option<(Instant, f32)>,
}

impl CompileBanner {
    fn fraction(self, now: Instant) -> Option<f32> {
        let (start, from) = self.slide?;
        let progress = layout_progress(start, now)?;
        let target = if self.visible { 1. } else { 0. };
        Some(from + (target - from) * progress)
    }
}

pub(super) struct WorkspaceBuild {
    banner: Cell<CompileBanner>,
    pub(super) queued: bool,
    force_next: bool,
    outcome: Option<Result<BuildResult, String>>,
    /// Monotonic counter bumped every time `outcome` is set or invalidated,
    /// so views can cache per-build derivations keyed on it.
    pub(super) outcome_generation: u64,
    show_error_log: bool,
    pub(super) sync_error: Option<String>,
    /// A forward SyncTeX jump landed while this project’s tab was inactive:
    /// the jump is stored in the preview, and revealing the preview pane is
    /// deferred until the tab becomes active again.
    pub(super) pending_sync_reveal: bool,
    pub(super) preview: Entity<PdfViewport>,
}

impl WorkspaceBuild {
    pub(super) fn new(cx: &mut Context<Library>) -> Self {
        let owner = cx.weak_entity();
        Self {
            banner: Cell::default(),
            queued: true,
            force_next: false,
            outcome: None,
            outcome_generation: 0,
            show_error_log: false,
            sync_error: None,
            pending_sync_reveal: false,
            preview: cx.new(move |cx| PdfViewport::new(owner, cx)),
        }
    }

    pub(super) fn set_outcome(&mut self, outcome: Option<Result<BuildResult, String>>) {
        self.outcome = outcome;
        self.outcome_generation = self.outcome_generation.wrapping_add(1);
    }

    pub(super) fn invalidate(&mut self, cx: &mut App) {
        self.queued = true;
        self.set_outcome(None);
        self.show_error_log = false;
        self.sync_error = None;
        self.pending_sync_reveal = false;
        self.preview.update(cx, |preview, _| preview.clear_sync());
    }

    pub(super) fn pdf(&self) -> Option<&Path> {
        self.outcome.as_ref()?.as_ref().ok()?.pdf.as_deref()
    }

    pub(super) fn log(&self) -> Option<&str> {
        match self.outcome.as_ref()? {
            Ok(result) => Some(result.log.trim()),
            Err(error) => Some(error),
        }
    }
}

impl Library {
    pub(super) fn start_queued_build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A window dialog blocks only the active tab's build: the dialog
        // belongs to that tab (or Home), while an inactive tab's queued
        // build is background work already gated by its own lanes above.
        // Blocking it would strand the queued build, since activating the
        // tab again does not retry it.
        if self.busy(WriteLane::PROJECT_IDLE)
            || (self.is_active_tab() && window.has_active_dialog(cx))
        {
            return;
        }
        // GPUI tests use a fixture compiler so opening a project never launches TeX.
        #[cfg(all(test, feature = "ui-tests"))]
        let Some(compiler) = self.test_compiler else {
            return;
        };
        let has_edits = self.has_unsaved_changes(&Navigation::Projects, cx);
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.build.queued)
        else {
            return;
        };
        selection.build.queued = false;
        let force = std::mem::take(&mut selection.build.force_next);
        if has_edits {
            selection
                .build
                .set_outcome(Some(Err("Save pending changes before compiling.".into())));
            cx.notify();
            return;
        }

        let project = selection.project.clone();
        self.cancel_realtime_preview();
        self.saved_build_revision = self.preview_revision;
        self.displayed_preview_revision = self.preview_revision;
        let id = project.id.clone();
        let sequence = self.project_open_sequence;
        let projects = self.projects_dir.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let run_cancel = cancel.clone();
        let compile = cx.background_executor().spawn(async move {
            #[cfg(all(test, feature = "ui-tests"))]
            let result = compiler(&projects, &project, &run_cancel, force).map(|build| {
                let preview = build
                    .pdf
                    .as_ref()
                    .map(|_| retain_compiled_pdf(&projects, &project, &run_cancel));
                (build, preview)
            });
            #[cfg(not(all(test, feature = "ui-tests")))]
            let result = project
                .latex_engine()
                .and_then(TexToolchain::for_engine)
                .and_then(|toolchain| {
                    compile_project_with_preview(
                        &projects,
                        &project,
                        &toolchain,
                        &run_cancel,
                        force,
                    )
                });
            result.map_err(|error| error.to_string())
        });
        let (finished_sender, finished) = async_channel::bounded(1);
        let task = cx.spawn_in(window, async move |library, cx| {
            let (result, preview) = match compile.await {
                Ok((build, preview)) => (Ok(build), preview),
                Err(error) => (Err(error), None),
            };
            finished_sender.close();
            let _ = library.update_in(cx, |library, window, cx| {
                library.finish_build(&id, sequence, result, preview, window, cx);
            });
        });
        self.build_task = Some(RunningBuild {
            cancel,
            finished,
            show_banner: false,
            _banner_delay: Self::delay_compile_banner(cx),
            _task: task,
        });
        cx.notify();
    }

    fn finish_build(
        &mut self,
        id: &str,
        sequence: u64,
        result: Result<BuildResult, String>,
        preview: Option<io::Result<refract_native::tex::RetainedPdf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.build_task = None;
        if let Some(selection) = &mut self.selection
            && selection.project.id == id
            && self.project_open_sequence == sequence
            && !selection.build.queued
        {
            // Prime one private snapshot on the first successful open. A
            // second worker is still created only when edits overlap.
            #[cfg(not(all(test, feature = "ui-tests")))]
            if !self.preview_dirty
                && self.preview_build_tasks.is_empty()
                && !selection.project_settings.engine_pending()
                && selection.build.outcome_generation == 0
                && result.as_ref().is_ok_and(|r| r.pdf.is_some())
                && selection.project.latex_engine().ok() == Some(LatexEngine::BloodTex)
                && let Some(saved) = selection
                    .tabs
                    .iter()
                    .find(|tab| tab.path.as_str() == selection.project.root_file())
                    .and_then(|tab| tab.editor.as_ref()?.as_ref().ok())
                    .map(|editor| editor.saved.clone())
            {
                let project = selection.project.clone();
                let projects = self.projects_dir.clone();
                let project_id = project.id.clone();
                let revision = self.preview_revision;
                let cancel = Arc::new(AtomicBool::new(false));
                let run_cancel = cancel.clone();
                let (finished_sender, finished) = async_channel::bounded(1);
                let compile = cx.background_executor().spawn(async move {
                    if let Ok(tools) = TexToolchain::for_engine(LatexEngine::BloodTex) {
                        refract_native::tex::prime_preview(
                            &projects,
                            &project,
                            &tools,
                            &saved,
                            &run_cancel,
                        );
                    }
                    finished_sender.close();
                });
                let task = cx.spawn_in(window, async move |library, cx| {
                    compile.await;
                    let _ = library.update_in(cx, |library, window, cx| {
                        library.finish_realtime_preview(
                            &project_id,
                            sequence,
                            revision,
                            (Ok(None), None),
                            window,
                            cx,
                        );
                    });
                });
                self.preview_build_tasks.push(RunningPreview {
                    started: Instant::now(),
                    revision,
                    cancel,
                    finished,
                    pending_cancel: None,
                    _task: task,
                });
            }
            selection.build.set_outcome(Some(result));
            if let Some(preview) = preview.filter(|preview| {
                !matches!(preview, Err(error) if error.kind() == io::ErrorKind::Interrupted)
            }) {
                self.load_built_pdf(preview, window, cx);
            }
        }
        self.resume_after_write(window, cx);
        if self.preview_dirty
            && self.build_task.is_none()
            && self.can_start_preview()
            && !self.preparing_exit()
            && !self.has_pending_navigation()
        {
            self.start_realtime_preview(window, cx);
        }
    }

    fn active_preview_count(&self) -> usize {
        self.preview_build_tasks
            .iter()
            .filter(|preview| !preview.cancel.load(Ordering::Relaxed))
            .count()
    }

    fn can_start_preview(&self) -> bool {
        let max = MAX_CONCURRENT_PREVIEWS;
        self.active_preview_count() < max && self.preview_build_tasks.len() < max * 2
    }

    fn realtime_preview_enabled(&self) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            !selection.project_settings.engine_pending()
                && selection.project.latex_engine().ok() == Some(LatexEngine::BloodTex)
        })
    }

    /// Schedule an immediate BloodTex preview from in-memory editor
    /// buffers, independent of the 500 ms disk autosave debounce. Runs up to
    /// `MAX_CONCURRENT_PREVIEWS` overlapping compiles so rapid keystrokes
    /// pipeline continuously instead of waiting for the previous compile.
    pub(super) fn schedule_realtime_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(all(test, feature = "ui-tests"))]
        if self.test_preview_compiler.is_none() {
            return;
        }
        if !self.realtime_preview_enabled()
            || self.preparing_exit()
            || self.has_pending_navigation()
        {
            return;
        }
        self.preview_dirty = true;
        self.preview_revision = self.preview_revision.wrapping_add(1);
        if !self.can_start_preview() {
            // All preview slots are busy: cap the oldest non-cancelled compile
            // at 250 ms so slow compilers yield slots to newer edits.
            if let Some(oldest) = self.preview_build_tasks.iter_mut().find(|preview| {
                preview.pending_cancel.is_none() && !preview.cancel.load(Ordering::Relaxed)
            }) {
                let delay = cx.background_executor().timer(Duration::from_millis(250));
                let cancel = oldest.cancel.clone();
                oldest.pending_cancel = Some(cx.background_executor().spawn(async move {
                    delay.await;
                    cancel.store(true, Ordering::Relaxed);
                }));
            }
            return;
        }
        if self.preview_dispatch.is_some() || self.build_task.is_some() {
            return;
        }
        // Ultra-fast same-frame path for warm single-line BloodTex deltas:
        // runs in-turn before Present() (~0.3–1 ms) so editor text and the
        // fully compiled BloodTex PDF land in the exact same 60 Hz frame
        // (0-frame gap). Falls back seamlessly to the async 2-worker pipeline
        // on any miss or full-PDF reply.
        #[cfg(all(windows, feature = "portable-pdf", not(test)))]
        if self.preview_build_tasks.is_empty()
            && let Some(selection) = &self.selection
            && let Some(single) = Self::single_dirty_overlay_entry(selection, cx)
            && let Ok(toolchain) = TexToolchain::for_engine(LatexEngine::BloodTex)
            && let Some((pdf, maybe_hint)) = refract_native::tex::try_compile_sync_delta(
                &self.projects_dir,
                &selection.project,
                &toolchain,
                &single.0,
                &single.1,
            )
        {
            let revision = self.preview_revision;
            if let Some(hint) = maybe_hint
                && self.try_apply_live_delta_sync(&pdf, &hint, window, cx)
            {
                self.preview_dirty = false;
                self.displayed_preview_revision = revision;
                return;
            }
            self.preview_dirty = false;
            self.displayed_preview_revision = revision;
            self.load_live_pdf(pdf, window, cx);
            return;
        }
        // Dispatch once after the input handler releases the editor so
        // synchronous edits in the same turn coalesce into one compile,
        // while separate keystrokes launch in parallel immediately.
        self.preview_dispatch = Some(cx.spawn_in(window, async move |library, cx| {
            let _ = library.update_in(cx, |library, window, cx| {
                library.preview_dispatch = None;
                library.start_realtime_preview(window, cx);
            });
        }));
    }

    #[cfg(all(windows, feature = "portable-pdf", not(test)))]
    fn single_dirty_overlay_entry(
        selection: &Selection,
        cx: &Context<Self>,
    ) -> Option<(String, Arc<str>)> {
        let mut found: Option<(String, Arc<str>)> = None;
        for tab in &selection.tabs {
            let Some(document) = tab.editor.as_ref().and_then(|e| e.as_ref().ok()) else {
                continue;
            };
            if !document.dirty && document.revision == document.saved_revision {
                continue;
            }
            if document.matches_saved(cx) {
                continue;
            }
            if found.is_some() {
                return None;
            }
            let text: Arc<str> = Arc::from(document.state.read(cx).value().as_str());
            found = Some((tab.path.as_str().to_owned(), text));
        }
        found
    }

    fn start_realtime_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preview_dirty
            || !self.realtime_preview_enabled()
            || !self.can_start_preview()
            || self.build_task.is_some()
            || self.preparing_exit()
            || self.has_pending_navigation()
        {
            return;
        }
        #[cfg(all(test, feature = "ui-tests"))]
        let Some(compiler) = self.test_preview_compiler else {
            self.preview_dirty = false;
            return;
        };
        let Some(selection) = &self.selection else {
            self.preview_dirty = false;
            return;
        };
        let overlay: Vec<(String, Arc<str>)> = selection
            .tabs
            .iter()
            .filter_map(|tab| {
                let document = tab.editor.as_ref()?.as_ref().ok()?;
                if !document.dirty && document.revision == document.saved_revision {
                    return None;
                }
                if document.matches_saved(cx) {
                    return None;
                }
                let text: Arc<str> = Arc::from(document.state.read(cx).value().as_str());
                Some((tab.path.as_str().to_owned(), text))
            })
            .collect();
        self.preview_dirty = false;
        if overlay.is_empty() {
            return;
        }
        let project = selection.project.clone();
        let id = project.id.clone();
        let sequence = self.project_open_sequence;
        let projects = self.projects_dir.clone();
        let revision = self.preview_revision;
        let cancel = Arc::new(AtomicBool::new(false));
        let run_cancel = cancel.clone();
        let (finished_sender, finished) = async_channel::bounded(1);
        #[cfg(all(windows, feature = "portable-pdf"))]
        let warm = if self.preview_build_tasks.is_empty() && overlay.len() == 1 {
            self.warm_page(window, cx)
        } else {
            None
        };
        let started = Instant::now();
        let compile = cx.background_executor().spawn(async move {
            #[cfg(all(test, feature = "ui-tests"))]
            let result = compiler(&projects, &project, &overlay, &run_cancel);
            #[cfg(not(all(test, feature = "ui-tests")))]
            let result = project
                .latex_engine()
                .and_then(TexToolchain::for_engine)
                .and_then(|toolchain| {
                    refract_native::tex::compile_project_draft_preview(
                        &projects,
                        &project,
                        &toolchain,
                        &overlay,
                        &run_cancel,
                    )
                });
            // Fuse a warm cache hit into the compile completion, with no
            // editor-thread wait and no second foreground/background round trip.
            #[cfg(all(windows, feature = "portable-pdf"))]
            let prepared = warm.and_then(|page| {
                if started.elapsed() > Duration::from_millis(4)
                    || run_cancel.load(Ordering::Relaxed)
                {
                    return None;
                }
                page.prepare(result.as_ref().ok()?.as_ref()?)
            });
            #[cfg(not(all(windows, feature = "portable-pdf")))]
            let prepared = None;
            finished_sender.close();
            (result, prepared)
        });
        let task = cx.spawn_in(window, async move |library, cx| {
            let result = compile.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.finish_realtime_preview(&id, sequence, revision, result, window, cx);
            });
        });
        self.preview_build_tasks.push(RunningPreview {
            started,
            revision,
            cancel,
            finished,
            pending_cancel: None,
            _task: task,
        });
    }

    fn finish_realtime_preview(
        &mut self,
        id: &str,
        sequence: u64,
        revision: u64,
        (result, prepared): PreviewCompletion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let latency = self
            .preview_build_tasks
            .iter()
            .find(|task| task.revision == revision)
            .map(|task| task.started.elapsed());
        #[cfg(all(windows, feature = "portable-pdf"))]
        let latency = latency.map(|total| {
            total.saturating_sub(
                prepared
                    .as_ref()
                    .map_or(Duration::ZERO, |delta| delta.elapsed),
            )
        });
        self.preview_build_tasks
            .retain(|preview| preview.revision != revision);
        let newer_than_saved = is_newer_revision(revision, self.saved_build_revision);
        let newer_than_displayed = is_newer_revision(revision, self.displayed_preview_revision);
        let still_dirty = self.selection.as_ref().is_some_and(|selection| {
            selection.tabs.iter().any(|tab| {
                tab.editor
                    .as_ref()
                    .and_then(|editor| editor.as_ref().ok())
                    .is_some_and(|document| {
                        (document.dirty || document.revision != document.saved_revision)
                            && !document.matches_saved(cx)
                    })
            })
        });
        if self.realtime_preview_enabled()
            && !self.preparing_exit()
            && self.build_task.is_none()
            && newer_than_saved
            && newer_than_displayed
            && still_dirty
            && self
                .selection
                .as_ref()
                .is_some_and(|selection| selection.project.id == id)
            && self.project_open_sequence == sequence
            && let Ok(Some(pdf)) = result
        {
            if let (Some(selection), Some(latency)) = (&mut self.selection, latency) {
                selection.build.preview.update(cx, |view, cx| {
                    view.record_live_compile(latency);
                    cx.notify();
                });
            }
            self.displayed_preview_revision = revision;
            // Any older still-running preview can never be displayed now:
            // cancel it in place while keeping its handle so exit/move waits
            // for cleanup.
            for preview in &self.preview_build_tasks {
                if !is_newer_revision(preview.revision, revision) {
                    preview.cancel();
                }
            }
            #[cfg(all(windows, feature = "portable-pdf"))]
            let published =
                prepared.is_some_and(|delta| self.publish_warm_delta(delta, window, cx));
            #[cfg(not(all(windows, feature = "portable-pdf")))]
            let published = {
                let _ = prepared;
                false
            };
            if !published {
                self.load_live_pdf(pdf, window, cx);
            }
        }
        if self.preview_dirty
            && self.build_task.is_none()
            && self.can_start_preview()
            && !self.preparing_exit()
            && !self.has_pending_navigation()
        {
            self.start_realtime_preview(window, cx);
        }
    }

    pub(super) fn cancel_realtime_preview(&mut self) {
        self.preview_dirty = false;
        self.preview_dispatch = None;
        for preview in self.preview_build_tasks.drain(..) {
            preview.cancel.store(true, Ordering::Relaxed);
        }
    }

    // Dropping the running build cancels its timer, including on replacement.
    fn delay_compile_banner(cx: &Context<Self>) -> Task<()> {
        let delay = cx.background_executor().timer(Duration::from_secs(1));
        cx.spawn(async move |library, cx| {
            delay.await;
            let _ = library.update(cx, |library, cx| {
                if let Some(build) = &mut library.build_task {
                    build.show_banner = true;
                    cx.notify();
                }
            });
        })
    }

    pub(super) fn interrupt_build_for_write(&mut self) {
        if let Some(build) = &self.build_task {
            build.cancel.store(true, Ordering::Relaxed);
            if let Some(selection) = &mut self.selection {
                selection.build.queued = true;
            }
        }
    }

    // TeX reads from the live project. Wait for it to release its files
    // before changing paths, and keep the next build queued until the write finishes.
    pub(super) fn prepare_entry_write(&mut self) -> impl Future<Output = ()> + use<> {
        self.interrupt_build_for_write();
        let preview_finished: Vec<_> = self
            .preview_build_tasks
            .iter()
            .map(|preview| preview.finished.clone())
            .collect();
        self.cancel_realtime_preview();
        self.saved_build_revision = self.preview_revision;
        self.displayed_preview_revision = self.preview_revision;
        let finished = self.build_task.as_ref().map(|build| build.finished.clone());
        async move {
            if let Some(finished) = finished {
                let _ = finished.recv().await;
            }
            for preview_finished in preview_finished {
                let _ = preview_finished.recv().await;
            }
        }
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn hold_test_build(
        &mut self,
        cx: &Context<Self>,
    ) -> (Arc<AtomicBool>, async_channel::Sender<()>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (release, finished) = async_channel::bounded(1);
        self.selection.as_mut().unwrap().build.queued = false;
        self.build_task = Some(RunningBuild {
            cancel: cancel.clone(),
            finished,
            show_banner: false,
            _banner_delay: Self::delay_compile_banner(cx),
            _task: cx.background_executor().spawn(async {}),
        });
        (cancel, release)
    }

    pub(super) fn stop_build(&mut self) {
        self.cancel_realtime_preview();
        if let Some(build) = &self.build_task {
            build.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(sync) = &self.sync_task {
            sync.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(selection) = &mut self.selection {
            selection.build.queued = false;
            selection.build.force_next = false;
        }
    }

    fn request_build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.build_task.is_some() {
            self.stop_build();
            cx.notify();
        } else if let Some(selection) = &mut self.selection {
            selection.build.invalidate(cx);
            selection.build.force_next = true;
            // Compiling reads the project from disk: flush queued edits
            // now (the build then waits for the save like any other lane).
            self.cancel_realtime_preview();
            self.flush_pending_saves(window, cx);
            self.start_queued_build(window, cx);
            cx.notify();
        }
    }

    pub(super) fn compile_pane(
        &self,
        selection: &Selection,
        pane_width: f32,
        window: &Window,
        palette: Palette,
        pages_opacity: Option<f32>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let build = &selection.build;
        let compiling = self.build_task.is_some();
        let retained = build.preview.read(cx).has_content();
        let cancelled = matches!(&build.outcome, Some(Ok(result)) if result.cancelled);
        let failure = !compiling
            && !cancelled
            && !build.queued
            && build.outcome.is_some()
            && build.pdf().is_none();
        let compile_label = if compiling {
            "Compiling…"
        } else if build.pdf().is_some() {
            "Compiled"
        } else if build.outcome.is_some() && !cancelled {
            "Errors"
        } else {
            "Compile"
        };
        let status = if compiling {
            "Compiling…"
        } else if build.queued {
            "Changes pending compilation"
        } else if build.pdf().is_some() {
            "PDF ready"
        } else {
            "PDF preview"
        };
        let visible = retained
            && self
                .build_task
                .as_ref()
                .is_some_and(|task| task.show_banner);
        let mut banner = build.banner.get();
        let now = cx.background_executor().now();
        if cx.reduce_motion() || !window.is_visible() || !retained {
            banner = CompileBanner {
                visible,
                slide: None,
            };
        } else if visible != banner.visible {
            let from = banner
                .fraction(now)
                .unwrap_or(if banner.visible { 1. } else { 0. });
            banner = CompileBanner {
                visible,
                slide: Some((now, from)),
            };
        }
        let fraction = if let Some(fraction) = banner.fraction(now) {
            window.request_animation_frame();
            fraction
        } else {
            banner.slide = None;
            if visible { 1. } else { 0. }
        };
        build.banner.set(banner);
        let body = if retained {
            // Hand the slide opacity to the preview entity (which owns the
            // pages render) and render it as a cached child view: the
            // backend reuses the subtree until the preview itself is
            // notified, so scroll, zoom, and page arrivals re-render only
            // the preview. An opacity change busts that cache explicitly.
            let sync_input_ready = build.pdf().is_some() && self.sync_task.is_none();
            let sidebar_moving = selection.sidebar_slide.get().is_some();
            if build.preview.read(cx).pages_opacity.get() != pages_opacity
                || build.preview.read(cx).sync_input_ready.get() != sync_input_ready
                || build.preview.read(cx).sidebar_moving.get() != sidebar_moving
            {
                build.preview.read(cx).pages_opacity.set(pages_opacity);
                build
                    .preview
                    .read(cx)
                    .sync_input_ready
                    .set(sync_input_ready);
                build.preview.read(cx).sidebar_moving.set(sidebar_moving);
                gpui::App::notify(cx, build.preview.entity_id());
            }
            build
                .preview
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element()
        } else if !failure {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(status))
                .when(build.queued, |pane| {
                    pane.child("Your preview will update after the document is compiled.")
                })
                .into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .id("preview-pane")
            .flex_1()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .bg(rgb(palette.selection))
            .border_l_1()
            .border_color(rgb(palette.border))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .flex_none()
                    .items_center()
                    .gap(px(if pane_width <= 560. {
                        1.
                    } else if pane_width <= 680. {
                        2.
                    } else {
                        6.
                    }))
                    .text_size(px(12.))
                    .px(px(if pane_width <= 560. {
                        6.
                    } else if pane_width <= 680. {
                        8.
                    } else {
                        16.
                    }))
                    .py(px(12.))
                    .bg(rgb(palette.canvas))
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .child(
                        preview_button("compile", true, palette, cx, Self::request_build)
                            .px(px(if pane_width <= 560. {
                                4.
                            } else if pane_width <= 680. {
                                6.
                            } else {
                                10.
                            }))
                            .gap(px(if pane_width <= 560. { 5. } else { 7. }))
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .tooltip(|window, cx| {
                                Tooltip::new("Compile document").build(window, cx)
                            })
                            .child(
                                svg()
                                    .path("refract/compile.svg")
                                    .size(px(16.))
                                    .text_color(rgb(palette.muted))
                                    .when(compiling && !cx.reduce_motion(), |icon| {
                                        icon.with_timed_transformation(
                                            TimedTransformation::rotation(
                                                Duration::from_secs(1),
                                                Transformation::default(),
                                            ),
                                        )
                                    }),
                            )
                            .child(compile_label),
                    )
                    .children(
                        self.pdf_controls(
                            build.preview.read(cx),
                            pane_width - 1.,
                            window,
                            palette,
                            cx,
                            preview_button(
                                "download-pdf",
                                build.pdf().is_some() && self.entry_write_task.is_none(),
                                palette,
                                cx,
                                Self::download_built_pdf,
                            )
                            .w(px(if pane_width <= 560. { 24. } else { 30. }))
                            .tooltip(|window, cx| Tooltip::new("Download PDF").build(window, cx))
                            .child(
                                svg()
                                    .path("refract/download.svg")
                                    .size(px(18.))
                                    .text_color(rgb(palette.muted)),
                            ),
                        ),
                    ),
            )
            .when(fraction > 0., |pane| {
                const BANNER_HEIGHT: f32 = 32.;
                const MESSAGE: &str = "Showing the last successful build while changes compile.";
                let height = BANNER_HEIGHT * fraction;
                pane.child(
                    div()
                        .id("compile-banner")
                        .flex_none()
                        .h(px(height))
                        .overflow_hidden()
                        .bg(rgb(palette.canvas))
                        .tooltip(|window, cx| Tooltip::new(MESSAGE).build(window, cx))
                        .child(
                            div()
                                .mt(px(height - BANNER_HEIGHT))
                                .px_3()
                                .py(px(6.))
                                .line_height(px(20.))
                                .truncate()
                                .text_color(rgb(palette.muted))
                                .child(MESSAGE),
                        ),
                )
            })
            .children(build.sync_error.clone().map(|error| {
                div()
                    .px_3()
                    .py_2()
                    .text_color(rgb(palette.warning))
                    .child(error)
            }))
            .children(selection.project_settings.error.clone().map(|error| {
                div()
                    .id("project-settings-error")
                    .debug_selector(|| "project-settings-error".to_owned())
                    .px_3()
                    .py_2()
                    .text_color(rgb(palette.warning))
                    .child(error)
            }))
            .when(failure, |pane| {
                pane.child(self.preview_error(selection, retained, palette, cx))
            })
            .child(div().flex_1().min_h(px(0.)).child(body))
    }

    fn preview_error(
        &self,
        selection: &Selection,
        retained: bool,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let build = &selection.build;
        let log = build.log().unwrap_or_default();
        let diagnostic = log
            .lines()
            .find_map(|line| Some((diagnostic_source(line)?, line)));
        let cause = diagnostic
            .as_ref()
            .and_then(|(_, line)| line.splitn(3, ':').nth(2).map(str::trim))
            .or_else(|| log.lines().find(|line| line.starts_with("! ")))
            .or_else(|| log.lines().find(|line| !line.trim().is_empty()))
            .unwrap_or("Check the build output for details, then compile again.");
        let location = log.lines().find(|line| {
            line.strip_prefix("l.")
                .is_some_and(|line| line.starts_with(|c: char| c.is_ascii_digit()))
        });
        let summary = location.map_or_else(|| cause.to_owned(), |line| format!("{cause} - {line}"));
        let position = diagnostic.map(|(position, _)| position).filter(|position| {
            selection
                .tree
                .as_ref()
                .and_then(|tree| tree.as_ref().ok())
                .is_some_and(|entries| tree_has_file(entries, &position.file))
        });
        let (error, surface) = if palette.canvas == 0x0a0a0a {
            (0xff6467, 0x301214)
        } else {
            (0xc10007, 0xfcebec)
        };
        div()
            .id("preview-error")
            .debug_selector(|| "preview-error".into())
            .flex()
            .flex_col()
            .flex_none()
            .items_start()
            .gap(px(8.))
            .mx(px(12.))
            .mt(px(8.))
            .p(px(20.))
            .max_h(if retained {
                gpui::relative(0.35)
            } else {
                gpui::relative(0.8)
            })
            .overflow_y_scroll()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(error))
            .bg(rgb(surface))
            .text_size(px(12.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(error))
                    .child("Could not compile"),
            )
            .child(summary)
            .child(if retained {
                "Showing the last successful PDF. Fix the issue and compile again."
            } else {
                "Resolve the issue, then compile again."
            })
            .when_some(position, |pane, position| {
                let label = format!("Go to line {} in {}", position.line, position.file);
                pane.child(tool_button(
                    "preview-error-source",
                    label,
                    false,
                    palette,
                    cx,
                    move |view, window, cx| {
                        view.jump_to_source_position(position.clone(), window, cx)
                    },
                ))
            })
            .child(tool_button(
                "preview-error-log",
                "View build output",
                build.show_error_log,
                palette,
                cx,
                |view, _, cx| {
                    if let Some(selection) = &mut view.selection {
                        selection.build.show_error_log = !selection.build.show_error_log;
                        cx.notify();
                    }
                },
            ))
            .when(build.show_error_log, |pane| {
                pane.child(
                    div()
                        .debug_selector(|| "preview-error-output".into())
                        .w_full()
                        .p(px(14.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .bg(rgb(palette.surface))
                        .font_family(monospace_font())
                        .line_height(px(20.))
                        .child(log.to_owned()),
                )
            })
    }
}

fn preview_button(
    id: &'static str,
    enabled: bool,
    palette: Palette,
    cx: &Context<Library>,
    activate: fn(&mut Library, &mut Window, &mut Context<Library>),
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(|| id.to_owned())
        .h(px(30.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .tab_index(5)
        .tab_stop(enabled)
        .when(!enabled, |button| button.opacity(0.45))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(palette.selection)))
                .focus(move |style| style.bg(rgb(palette.selection)))
                .on_click(cx.listener(move |library, event: &ClickEvent, window, cx| {
                    if matches!(event, ClickEvent::Mouse(_)) {
                        activate(library, window, cx);
                    }
                }))
                .on_key_down(
                    cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                        if (event.keystroke.key == "enter" || event.keystroke.key == "space")
                            && (id != "compile" || !event.is_held)
                        {
                            activate(library, window, cx);
                        }
                    }),
                )
        })
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Keystroke, Modifiers, TestAppContext};
    use gpui_component::Root;
    use refract_native::{ProjectSetting, create_project, update_project_setting};
    use std::fs;

    fn create_bloodtex_project(projects: &Path) -> Project {
        let project = create_project(projects, "Paper").unwrap();
        update_project_setting(
            projects,
            &project,
            ProjectSetting::Engine(LatexEngine::BloodTex),
        )
        .unwrap()
    }

    fn fixture_compile(
        projects: &Path,
        project: &Project,
        cancel: &AtomicBool,
        force: bool,
    ) -> io::Result<BuildResult> {
        assert!(!cancel.load(Ordering::Relaxed));
        let root = projects.join(&project.id);
        let source = fs::read_to_string(root.join("main.tex"))?;
        let pdf = root.join(".refract-build/main.pdf");
        fs::create_dir_all(pdf.parent().unwrap())?;
        if force {
            fs::write(pdf.with_file_name("forced.marker"), b"forced")?;
        }
        fs::write(&pdf, format!("%PDF-fixture\n{source}"))?;
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: "Fixture build output".into(),
            pdf: Some(pdf),
            cancelled: false,
        })
    }

    #[gpui::test]
    fn recompiles_saved_changes_and_downloads_the_latest_pdf(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let first_generation = cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.build.pdf().is_some());
            selection.build.outcome_generation
        });
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let editor = selection.tabs[0]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .clone();
            editor.update(app, |input, cx| input.focus(window, cx));
        });
        cx.simulate_input("New draft");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let pdf = selection
                .build
                .pdf()
                .expect("updated build should be ready");
            assert!(fs::read_to_string(pdf).unwrap().contains("New draft"));
        });
        let button = cx.debug_bounds("compile").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let build = &library.read(app).selection.as_ref().unwrap().build;
            assert!(
                build
                    .pdf()
                    .unwrap()
                    .with_file_name("forced.marker")
                    .is_file()
            );
            assert!(
                build.outcome_generation > first_generation,
                "recompiling must bump outcome_generation so log caches refresh"
            );
        });
        let download = cx.debug_bounds("download-pdf").unwrap();
        cx.simulate_click(download.center(), Modifiers::none());
        let output = profile.path().join("saved");
        cx.simulate_new_path_selection(|_| Some(output.clone()));
        cx.run_until_parked();
        assert!(!output.exists());
        assert!(
            fs::read_to_string(output.with_extension("pdf"))
                .unwrap()
                .contains("New draft")
        );
        // Each outcome transition bumps the generation exactly once, so a
        // completed build can never reuse the previous build's log cache.
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                let build = &mut view.selection.as_mut().unwrap().build;
                let generation = build.outcome_generation;
                build.invalidate(cx);
                assert_eq!(build.outcome_generation, generation + 1);
                build.set_outcome(Some(Err("fixture failure".into())));
                assert_eq!(build.outcome_generation, generation + 2);
            });
        });
    }

    #[gpui::test]
    fn compile_button_stops_a_running_build(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("compile").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        let (cancel, release) = cx.update(|_, app| {
            library.update(app, |view, cx| {
                let held = view.hold_test_build(cx);
                cx.notify();
                held
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(999));
        cx.run_until_parked();
        assert!(cx.debug_bounds("compile-banner").is_none());
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(cx.update(|_, app| library.read(app).build_task.as_ref().unwrap().show_banner));
        assert!(cx.debug_bounds("cancel-compile").is_none());
        let button = cx
            .debug_bounds("compile")
            .expect("the Compile button should be visible while compiling");
        cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
            is_held: true,
            prefer_character_input: false,
        });
        assert!(!cancel.load(Ordering::Relaxed));
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cancel.load(Ordering::Relaxed));
        cx.update(|_, app| {
            library.update(app, |view, _| {
                view.build_task = None;
                release.close();
            })
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn realtime_preview_runs_before_500ms_save_debounce_and_leaves_disk_untouched(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        fn fixture_preview(
            _projects: &Path,
            _project: &Project,
            overlay: &[(String, Arc<str>)],
            cancel: &AtomicBool,
        ) -> io::Result<Option<refract_native::tex::RetainedPdf>> {
            assert!(!cancel.load(Ordering::Relaxed));
            let text = overlay
                .iter()
                .find(|(path, _)| path == "main.tex")
                .map(|(_, content)| content.as_ref())
                .expect("main.tex overlay");
            let pdf = format!("%PDF-preview\n{text}");
            Ok(Some(refract_native::tex::disk_pdf_fixture(pdf.as_bytes())?))
        }

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_bloodtex_project(&projects);
        let source_path = projects.join(&project.id).join("main.tex");
        let initial = fs::read_to_string(&source_path).unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.test_preview_compiler = Some(fixture_preview);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let initial_generation = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app)
                .document_generation()
        });
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 0), window, cx);
                editor.focus(window, cx);
            });
        });

        // Typing updates the preview immediately without waiting for the
        // 500 ms disk save debounce.
        cx.simulate_input("LIVE");
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            initial,
            "disk file must remain untouched during the 500 ms debounce"
        );
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(library.save_debounce_timer.is_some());
            let selection = library.selection.as_ref().unwrap();
            assert!(
                selection.build.outcome.is_none(),
                "live preview must not publish outcome or enable download"
            );
            assert!(
                selection.build.preview.read(app).document_generation() > initial_generation,
                "live preview must update immediately"
            );
        });

        // Still unsaved at 499 ms.
        cx.executor().advance_clock(Duration::from_millis(499));
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source_path).unwrap(), initial);

        // At 500 ms the debounced save writes to disk and runs the canonical build.
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            format!("LIVE{initial}")
        );
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let pdf = selection.build.pdf().expect("saved build should finish");
            assert!(fs::read_to_string(pdf).unwrap().contains("LIVE"));
            assert!(!selection.build.queued);
        });
    }

    #[gpui::test]
    fn pdf_latex_preview_waits_for_500ms_of_typing_inactivity(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let source = projects.join(&project.id).join("main.tex");
        let initial = fs::read_to_string(&source).unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.test_preview_compiler =
                    Some(|_, _, _, _| panic!("pdfLaTeX must compile saved source"));
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 0), window, cx);
                editor.focus(window, cx);
            });
        });

        cx.simulate_input("A");
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.simulate_input("B");
        cx.executor().advance_clock(Duration::from_millis(499));
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source).unwrap(), initial);
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(library.preview_build_tasks.is_empty());
            assert!(library.selection.as_ref().unwrap().build.pdf().is_none());
        });

        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source).unwrap(), format!("AB{initial}"));
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let pdf = selection
                .build
                .pdf()
                .expect("autosave should compile the project");
            assert!(fs::read_to_string(pdf).unwrap().contains("AB"));
        });
    }

    #[gpui::test]
    fn realtime_preview_caps_slow_compile_at_250ms_and_restarts_with_latest_buffer(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        fn fixture_preview(
            _projects: &Path,
            _project: &Project,
            overlay: &[(String, Arc<str>)],
            cancel: &AtomicBool,
        ) -> io::Result<Option<refract_native::tex::RetainedPdf>> {
            assert!(!cancel.load(Ordering::Relaxed));
            let text = overlay
                .iter()
                .find(|(path, _)| path == "main.tex")
                .map(|(_, content)| content.as_ref())
                .expect("main.tex overlay");
            let pdf = format!("%PDF-preview\n{text}");
            Ok(Some(refract_native::tex::disk_pdf_fixture(pdf.as_bytes())?))
        }

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_bloodtex_project(&projects);
        let id = project.id.clone();
        let source_path = projects.join(&project.id).join("main.tex");
        let initial = fs::read_to_string(&source_path).unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_preview_compiler = Some(fixture_preview);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let (sequence, initial_generation) = cx.update(|_, app| {
            let library = library.read(app);
            (
                library.project_open_sequence,
                library
                    .selection
                    .as_ref()
                    .unwrap()
                    .build
                    .preview
                    .read(app)
                    .document_generation(),
            )
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let mut senders = Vec::new();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                // Fill every concurrent preview slot so the next edit caps
                // the oldest running preview at 250 ms.
                for slot in 0..MAX_CONCURRENT_PREVIEWS {
                    let (tx, finished) = async_channel::bounded(1);
                    senders.push(tx);
                    let slot_cancel = if slot == 0 {
                        cancel.clone()
                    } else {
                        Arc::new(AtomicBool::new(false))
                    };
                    view.preview_build_tasks.push(RunningPreview {
                        started: Instant::now(),
                        revision: slot as u64,
                        cancel: slot_cancel,
                        finished,
                        pending_cancel: None,
                        _task: cx.background_executor().spawn(async {}),
                    });
                }
                let editor = view.active_editor().unwrap();
                editor.update(cx, |editor, cx| {
                    editor.set_cursor_position(
                        gpui_component::input::Position::new(0, 0),
                        window,
                        cx,
                    );
                    editor.focus(window, cx);
                });
            });
        });

        // Typing while all preview slots are busy does not cancel immediately.
        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("X").unwrap(), app);
            window.dispatch_keystroke(Keystroke::parse("Y").unwrap(), app);
        });
        assert!(!cancel.load(Ordering::Relaxed));
        cx.executor().advance_clock(Duration::from_millis(249));
        cx.run_until_parked();
        assert!(!cancel.load(Ordering::Relaxed));
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(cancel.load(Ordering::Relaxed));

        // Finishing the cancelled oldest preview does not publish stale output
        // and immediately launches a preview with the newest buffer ("XY...").
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.finish_realtime_preview(&id, sequence, 0, (Ok(None), None), window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            initial,
            "disk file must still be untouched before 500 ms"
        );
        cx.update(|_, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert!(preview.document_generation() > initial_generation);
        });
    }

    #[gpui::test]
    fn parallel_previews_display_newer_frame_and_cancel_older_runs(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        fn fixture_preview(
            _projects: &Path,
            _project: &Project,
            overlay: &[(String, Arc<str>)],
            cancel: &AtomicBool,
        ) -> io::Result<Option<refract_native::tex::RetainedPdf>> {
            assert!(!cancel.load(Ordering::Relaxed));
            let text = overlay
                .iter()
                .find(|(path, _)| path == "main.tex")
                .map(|(_, content)| content.as_ref())
                .expect("main.tex overlay");
            let pdf = format!("%PDF-preview\n{text}");
            Ok(Some(refract_native::tex::disk_pdf_fixture(pdf.as_bytes())?))
        }

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_bloodtex_project(&projects);
        let id = project.id.clone();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_preview_compiler = Some(fixture_preview);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let (sequence, initial_generation) = cx.update(|_, app| {
            let library = library.read(app);
            (
                library.project_open_sequence,
                library
                    .selection
                    .as_ref()
                    .unwrap()
                    .build
                    .preview
                    .read(app)
                    .document_generation(),
            )
        });
        let cancel1 = Arc::new(AtomicBool::new(false));
        let cancel2 = Arc::new(AtomicBool::new(false));
        let (_tx1, finished1) = async_channel::bounded(1);
        let (_tx2, finished2) = async_channel::bounded(1);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                let editor = view.active_editor().unwrap();
                editor.update(cx, |editor, cx| {
                    editor.set_cursor_position(
                        gpui_component::input::Position::new(0, 0),
                        window,
                        cx,
                    );
                    editor.focus(window, cx);
                });
                view.preview_revision = 2;
                view.preview_build_tasks.push(RunningPreview {
                    started: Instant::now(),
                    revision: 1,
                    cancel: cancel1.clone(),
                    finished: finished1,
                    pending_cancel: None,
                    _task: cx.background_executor().spawn(async {}),
                });
                view.preview_build_tasks.push(RunningPreview {
                    started: Instant::now(),
                    revision: 2,
                    cancel: cancel2.clone(),
                    finished: finished2,
                    pending_cancel: None,
                    _task: cx.background_executor().spawn(async {}),
                });
            });
        });
        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("A").unwrap(), app);
        });
        // Neither older preview is cancelled just because another edit landed.
        assert!(!cancel1.load(Ordering::Relaxed));
        assert!(!cancel2.load(Ordering::Relaxed));

        // Revision 2 finishes first: it displays immediately and cancels rev 1.
        let pdf2 = refract_native::tex::disk_pdf_fixture(b"%PDF-rev2\n").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.finish_realtime_preview(&id, sequence, 2, (Ok(Some(pdf2)), None), window, cx);
                assert_eq!(view.displayed_preview_revision, 2);
                assert_eq!(
                    view.selection
                        .as_ref()
                        .unwrap()
                        .build
                        .preview
                        .read(cx)
                        .live_sample_count(),
                    1
                );
                assert!(cancel1.load(Ordering::Relaxed));
            });
        });
        let gen_after_rev2 = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app)
                .document_generation()
        });
        assert!(gen_after_rev2 > initial_generation);

        // Revision 1 finishes later: discarded because rev 2 is already shown.
        let pdf1 = refract_native::tex::disk_pdf_fixture(b"%PDF-rev1\n").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.finish_realtime_preview(&id, sequence, 1, (Ok(Some(pdf1)), None), window, cx);
                assert_eq!(view.displayed_preview_revision, 2);
                assert_eq!(
                    view.selection
                        .as_ref()
                        .unwrap()
                        .build
                        .preview
                        .read(cx)
                        .live_sample_count(),
                    1
                );
            });
        });
        let gen_after_rev1 = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app)
                .document_generation()
        });
        assert_eq!(gen_after_rev1, gen_after_rev2);
    }

    #[gpui::test]
    fn inactive_tab_build_is_not_blocked_by_another_tabs_dialog(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let alpha = create_project(&projects, "Alpha").unwrap();
        let beta = create_project(&projects, "Beta").unwrap();
        let beta_id = beta.id.clone();
        cx.update(initialize_app);
        let mut tabs = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view =
                cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
            tabs = Some(view.clone());
            Root::new(view, window, cx)
        });
        let tabs = tabs.unwrap();
        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| {
                tabs.open_project(alpha, window, cx);
                tabs.open_project(beta, window, cx);
            });
        });
        cx.run_until_parked();
        let beta_view = cx.update(|_, app| {
            tabs.read(app)
                .projects
                .iter()
                .find(|tab| tab.id == beta_id)
                .expect("beta tab")
                .view
                .clone()
        });
        // Both tabs opened before any fixture compiler was installed, so
        // their initial queued builds have not run yet.
        cx.update(|_, app| {
            beta_view.update(app, |view, _| {
                view.test_compiler = Some(fixture_compile);
            });
        });
        // Open a dialog in the active tab's window.
        cx.update(|window, app| {
            let _answer = crate::prompt_view::open(window, app, "Sorting", None, "OK", None);
            assert!(window.has_active_dialog(app));
        });
        // The inactive tab's resume must still start its queued build: the
        // dialog belongs to the active tab, and nothing would retry the
        // inactive tab's build when it is activated again.
        cx.update(|window, app| {
            beta_view.update(app, |view, cx| {
                assert!(!view.is_active_tab());
                assert!(view.selection.as_ref().unwrap().build.queued);
                view.start_queued_build(window, cx);
                assert!(view.build_task.is_some());
                assert!(!view.selection.as_ref().unwrap().build.queued);
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            assert!(
                beta_view
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .build
                    .pdf()
                    .is_some()
            );
        });
        cx.update(|window, app| {
            window.close_dialog(app);
            assert!(!window.has_active_dialog(app));
        });
    }
}
