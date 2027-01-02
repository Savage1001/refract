//! Source autosave, version snapshots and the work they unblock.
use super::*;

impl Library {
    /// After clearing the completed task, give queued edits first chance to
    /// start. A pending debounce owns the next snapshot. Navigation checks
    /// the write gates again before switching projects or closing.
    pub(super) fn resume_after_write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_next_save(window, cx);
        if self.snapshot_timer.is_none() {
            self.start_snapshot(window, cx);
        }
        self.resume_navigation(window, cx);
        cx.notify();
    }

    pub(super) fn save_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(file) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.file.clone())
        {
            self.queue_save(&file, true, window, cx);
        }
    }

    pub(super) fn queue_save(
        &mut self,
        file: &ProjectFilePath,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The typing path checks the dirty flag only. Explicit saves also
        // compare the rope for programmatic edits (`set_value` emits no
        // `Change`), which is alloc-free but not the per-keystroke path.
        if let Some(selection) = &mut self.selection
            && selection.tabs.iter().any(|tab| {
                tab.path == file
                    && tab
                        .editor
                        .as_ref()
                        .and_then(|editor| editor.as_ref().ok())
                        .is_some_and(|editor| {
                            editor.dirty || (explicit && !editor.matches_saved(cx))
                        })
            })
        {
            selection.build.invalidate(cx);
            self.interrupt_build_for_write();
        }
        // Queue the path so later edits can share one write of the latest document.
        if let Some(queued) = self
            .save_queue
            .iter_mut()
            .find(|queued| queued.file == file)
        {
            queued.explicit |= explicit;
        } else {
            self.save_queue.push_back(SourceSave {
                file: file.clone(),
                explicit,
            });
        }
        if explicit {
            self.cancel_realtime_preview();
            self.flush_pending_saves(window, cx);
            // An explicit save can drain the queue without a write (the
            // text already matches disk); resume on the next tick so a
            // queued build runs instead of staying invalidated forever.
            cx.spawn_in(window, async move |library, cx| {
                let _ = library.update_in(cx, |library, window, cx| {
                    library.resume_navigation(window, cx);
                    if library.save_task.is_none() && library.save_queue.is_empty() {
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.schedule_save_debounce(window, cx);
            self.schedule_realtime_preview(window, cx);
        }
    }

    /// Debounce autosaves: each edit resets the 500ms idle timer (mirroring
    /// `schedule_draft_save` for chat drafts) instead of writing per keystroke.
    fn schedule_save_debounce(&mut self, window: &Window, cx: &mut Context<Self>) {
        let delay = cx.background_executor().timer(Duration::from_millis(500));
        self.save_debounce_timer = Some(cx.spawn_in(window, async move |library, cx| {
            delay.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.save_debounce_timer = None;
                library.start_next_save(window, cx);
                // The drain may have started no write (text already equals
                // disk, e.g. edits undone within the debounce window): no
                // save completion callback follows, so resume queued
                // navigation/builds and report the lane going idle here.
                library.resume_navigation(window, cx);
                if library.save_task.is_none() && library.save_queue.is_empty() {
                    cx.notify();
                }
            });
        }));
    }

    /// Flush any pending debounced save now: cancel the timer and start the
    /// write lane. Used by explicit saves, before compiling, and on navigation.
    pub(super) fn flush_pending_saves(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.save_debounce_timer = None;
        self.start_next_save(window, cx);
    }

    pub(super) fn start_next_save(&mut self, window: &Window, cx: &mut Context<Self>) {
        // Lane-completion callbacks land here directly; an armed debounce
        // timer means the editor is still in a typing burst, so defer to
        // the timer instead of writing early. Explicit flushes clear the
        // timer before calling, as does the timer callback itself.
        if self.save_debounce_timer.is_some() {
            return;
        }
        if self.busy(WriteLane::SAVE_SNAPSHOT) {
            return;
        }
        let (project, file, explicit, expected, edited, had_save_error, edited_revision) = loop {
            let Some(selection) = &mut self.selection else {
                self.save_queue.clear();
                return;
            };
            let Some(SourceSave { file, explicit }) = self.save_queue.pop_front() else {
                return;
            };
            let Some(document) = selection
                .tabs
                .iter_mut()
                .find(|tab| tab.path == file)
                .and_then(|tab| tab.editor.as_mut()?.as_mut().ok())
            else {
                continue;
            };
            if document.matches_saved(cx) {
                let cleared_error = document.save_error.take().is_some();
                document.dirty = false;
                document.saved_revision = document.revision;
                if explicit && !cleared_error {
                    self.show_toast("File saved", false, window, cx);
                } else if cleared_error {
                    cx.notify();
                }
                continue;
            }
            // The one full materialization per actual write (not per keystroke).
            let edited: Arc<str> = Arc::from(document.state.read(cx).value().as_str());
            let had_save_error = document.save_error.is_some();
            document.save_error = None;
            // Snapshot taken: edits during the flight set `dirty` again.
            document.dirty = false;
            break (
                selection.project.clone(),
                file,
                explicit,
                document.saved.clone(),
                edited,
                had_save_error,
                document.revision,
            );
        };
        let path = self.projects_dir.clone();
        let saved_file = file.clone();
        let save = cx.background_executor().spawn(async move {
            save_source(&path, &project, &saved_file, &expected, &edited).map(move |()| {
                let (hash, len) = editor_views::source_digest(&edited);
                (edited, hash, len)
            })
        });
        self.save_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = save.await;
            let saved = result.is_ok();
            let _ = library.update_in(cx, |library, window, cx| {
                library.save_task = None;
                // Only re-render Library when a visible status changed: the
                // error banner appeared/cleared, or an explicit-save toast.
                let mut status_changed = false;
                // A failed write drops its queued retry only when no newer
                // edit arrived while it was in flight: a newer queued entry
                // carries text this failure says nothing about.
                let mut drop_failed_queued = false;
                if let Some(selection) = &mut library.selection {
                    if let Some(document) = selection
                        .tabs
                        .iter_mut()
                        .find(|tab| tab.path == file)
                        .and_then(|tab| tab.editor.as_mut()?.as_mut().ok())
                    {
                        match result {
                            Ok((saved, hash, len)) => {
                                status_changed |= had_save_error;
                                document.saved = saved;
                                document.saved_hash = hash;
                                document.saved_len = len;
                                document.saved_revision = edited_revision;
                            }
                            Err(error) => {
                                status_changed = true;
                                document.save_error = Some(error.to_string());
                                document.dirty = true;
                                drop_failed_queued = document.revision == edited_revision;
                            }
                        }
                    } else if result.is_err() {
                        // The tab closed while saving: no newer edit can be
                        // queued for it.
                        drop_failed_queued = true;
                    }
                    if saved
                        && selection.tool == Some(WorkspaceTool::Comments)
                        && library.save_queue.is_empty()
                    {
                        library.load_comments(cx);
                    }
                }
                if drop_failed_queued {
                    library.save_queue.retain(|queued| queued.file != file);
                }
                if saved {
                    if explicit {
                        library.show_toast("File saved", false, window, cx);
                        status_changed = true;
                    }
                    library.schedule_snapshot(window, cx);
                }
                library.start_next_save(window, cx);
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                // Also notify when the save lane drained to idle: panes
                // render `busy(PROJECT_IDLE)` controls from Library renders.
                if status_changed || (library.save_task.is_none() && library.save_queue.is_empty())
                {
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn schedule_snapshot(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.snapshot_needed = true;
        let delay = cx.background_executor().timer(Duration::from_secs(3));
        self.snapshot_timer = Some(cx.spawn_in(window, async move |library, cx| {
            delay.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.snapshot_timer = None;
                library.start_snapshot(window, cx);
            });
        }));
    }

    pub(super) fn start_snapshot(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.snapshot_needed || self.busy(WriteLane::SAVE_SNAPSHOT) {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        self.snapshot_needed = false;
        self.snapshot_timer = None;
        let snapshot = cx.background_executor().spawn(async move {
            let outcome = snapshot_project_with_retention(&path, &project)?.1;
            let versions = list_versions(&path, &project)?;
            Ok::<_, io::Error>((versions, outcome))
        });
        self.snapshot_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = snapshot.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.snapshot_task = None;
                if let Some(selection) = &mut library.selection {
                    match result {
                        Ok((versions, outcome)) => {
                            selection.pruned_versions += outcome.pruned_versions;
                            selection.removed_orphan_archives += outcome.removed_orphan_archives;
                            selection.versions = Some(Ok(versions));
                        }
                        Err(error) => selection.versions = Some(Err(error)),
                    }
                }
                library.resume_after_write(window, cx);
            });
        }));
        cx.notify();
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{initialize_app, test_support::mount_library};
    use gpui::{Keystroke, TestAppContext};
    use std::fs;

    /// A save that fails after newer edits re-queued the file must keep
    /// those edits queued: the failure was about the older text, and
    /// dropping the entry would leave the newer text unsaved until the
    /// user edited again.
    #[gpui::test]
    fn newer_edits_typed_during_a_failed_save_stay_queued(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let id = "c0ffee00-1234-4abc-9def-0123456789ab";
        let project_dir = projects.join(id);
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        let source_path = project_dir.join("main.tex");
        fs::write(&source_path, "Original\n").unwrap();
        let project = refract_native::list_projects(&projects)
            .unwrap()
            .pop()
            .unwrap();

        cx.update(initialize_app);
        let (library, cx) = mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 8), window, cx);
                editor.focus(window, cx);
            });
        });

        // First edit, flushed into an in-flight save.
        cx.simulate_input("A");
        cx.update(|window, app| {
            library.update(app, |library, cx| library.flush_pending_saves(window, cx));
            // A newer edit lands while that write is still in flight: it
            // re-queues the file behind the running save.
            window.dispatch_keystroke(Keystroke::parse("B").unwrap(), app);
        });
        cx.update(|_, app| assert!(library.read(app).save_task.is_some()));

        // The in-flight write now fails (the file changed on disk).
        fs::write(&source_path, "External edit\n").unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(
                library
                    .save_queue
                    .iter()
                    .any(|queued| queued.file.as_str() == "main.tex"),
                "newer edits typed during the failed save must stay queued"
            );
            let document = library.selection.as_ref().unwrap().tabs[0]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(document.save_error.is_some());
        });

        // Once the transient obstruction clears, the queued newer edit
        // autosaves without another keystroke.
        fs::write(&source_path, "Original\n").unwrap();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source_path).unwrap(), "OriginalAB\n");
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(library.save_queue.is_empty());
            assert!(library.save_task.is_none());
        });
    }

    /// Without a newer edit the failed entry is dropped, so a retry only
    /// comes from an explicit save or the next edit.
    #[gpui::test]
    fn a_failed_save_without_newer_edits_leaves_nothing_queued(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let id = "c0ffee00-5678-4abc-9def-0123456789ab";
        let project_dir = projects.join(id);
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        let source_path = project_dir.join("main.tex");
        fs::write(&source_path, "Original\n").unwrap();
        let project = refract_native::list_projects(&projects)
            .unwrap()
            .pop()
            .unwrap();

        cx.update(initialize_app);
        let (library, cx) = mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 8), window, cx);
                editor.focus(window, cx);
            });
        });

        cx.simulate_input("A");
        cx.update(|window, app| {
            library.update(app, |library, cx| library.flush_pending_saves(window, cx));
        });
        fs::write(&source_path, "External edit\n").unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(
                !library
                    .save_queue
                    .iter()
                    .any(|queued| queued.file.as_str() == "main.tex"),
                "a failure with no newer edit must not leave a retry queued"
            );
            assert!(library.save_task.is_none());
        });
    }
}
