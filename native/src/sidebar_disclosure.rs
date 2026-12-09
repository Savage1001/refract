use super::{collect_expanded_folders, workspace_motion::layout_progress};
use gpui::{
    App, FocusHandle, Pixels, SharedString, Size, Svg, Transformation, Window, px, radians, svg,
};
use refract_native::ProjectEntry;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    time::Instant,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DisclosureTarget {
    Outline,
    Folder(SharedString),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct SidebarGeometry {
    viewport: Size<Pixels>,
    sidebar_width: Pixels,
}

impl SidebarGeometry {
    pub(super) fn new(window: &Window, sidebar_width: f32) -> Self {
        Self {
            viewport: window.viewport_size(),
            sidebar_width: px(sidebar_width),
        }
    }
}

struct Motion {
    target: DisclosureTarget,
    trigger: FocusHandle,
    geometry: SidebarGeometry,
    extent: Pixels,
    from: Pixels,
    to: Pixels,
    start: Instant,
    frame_time: Instant,
    paused_at: Option<Instant>,
}

impl Motion {
    fn height(&self, now: Instant) -> Option<Pixels> {
        let progress = layout_progress(self.start, self.paused_at.unwrap_or(now))?;
        Some(self.from + (self.to - self.from) * progress)
    }
}

pub(super) struct DisclosureFrame {
    pub(super) target: DisclosureTarget,
    pub(super) height: Pixels,
    pub(super) extent: Pixels,
}

pub(super) fn disclosure_chevron(expanded: bool, frame: Option<&DisclosureFrame>) -> Svg {
    let openness = frame
        .filter(|frame| frame.extent > px(0.))
        .map_or(f32::from(u8::from(expanded)), |frame| {
            (frame.height / frame.extent).clamp(0., 1.)
        });
    rotating_chevron(openness)
}

pub(super) fn rotating_chevron(openness: f32) -> Svg {
    svg().path("refract/chevron-right.svg").with_transformation(
        Transformation::default().with_rotation(radians(openness * std::f32::consts::FRAC_PI_2)),
    )
}

#[derive(Clone)]
pub(super) struct FolderFocus {
    pub(super) trigger: FocusHandle,
}

#[derive(Default)]
pub(super) struct SidebarDisclosure {
    motion: RefCell<Option<Motion>>,
    folders: RefCell<HashMap<SharedString, FolderFocus>>,
}

impl SidebarDisclosure {
    pub(super) fn folder_focus(&self, path: &SharedString, cx: &App) -> FolderFocus {
        self.folders
            .borrow_mut()
            .entry(path.clone())
            .or_insert_with(|| FolderFocus {
                trigger: cx.focus_handle().tab_stop(true).tab_index(1),
            })
            .clone()
    }

    pub(super) fn tree_changed(&self, entries: &[ProjectEntry]) {
        self.settle_folder();
        let mut folders = self.folders.borrow_mut();
        if !folders.is_empty() {
            let mut paths = HashSet::new();
            collect_expanded_folders(entries, &mut paths);
            folders.retain(|path, _| paths.contains(path.as_ref()));
        }
    }

    fn settle_folder(&self) {
        let mut motion = self.motion.borrow_mut();
        if motion
            .as_ref()
            .is_some_and(|motion| matches!(motion.target, DisclosureTarget::Folder(_)))
        {
            motion.take();
        }
    }

    pub(super) fn take_outline_height(&self) -> Option<Pixels> {
        let mut motion = self.motion.borrow_mut();
        if motion.as_ref()?.target != DisclosureTarget::Outline {
            return None;
        }
        motion
            .take()
            .and_then(|motion| motion.height(motion.frame_time))
    }

    pub(super) fn settle(&self) -> bool {
        self.motion.borrow_mut().take().is_some()
    }

    pub(super) fn hold(&self) {
        if let Some(motion) = self.motion.borrow_mut().as_mut()
            && motion.paused_at.is_none()
        {
            motion.paused_at = Some(motion.frame_time);
        }
    }

    pub(super) fn resume(&self, cx: &App) -> bool {
        let mut active = self.motion.borrow_mut();
        let Some(motion) = active.as_mut() else {
            return false;
        };
        let Some(paused_at) = motion.paused_at.take() else {
            return false;
        };
        motion.start += cx
            .background_executor()
            .now()
            .saturating_duration_since(paused_at);
        true
    }

    // Disclosure animation inputs (target, trigger geometry, extent, and
    // direction) are all known at the single start call site.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        &self,
        target: DisclosureTarget,
        trigger: &FocusHandle,
        geometry: SidebarGeometry,
        extent: Pixels,
        expanding: bool,
        window: &Window,
        cx: &App,
    ) {
        let previous = self.motion.borrow_mut().take();
        if cx.reduce_motion() || !window.is_visible() {
            return;
        }
        let now = cx.background_executor().now();
        let from = previous
            .filter(|motion| motion.target == target && motion.geometry == geometry)
            .and_then(|motion| motion.height(now))
            .unwrap_or(if expanding { px(0.) } else { extent });
        let to = if expanding { extent } else { px(0.) };
        if (from - to).abs() >= px(0.5) {
            *self.motion.borrow_mut() = Some(Motion {
                target,
                trigger: trigger.clone(),
                geometry,
                extent,
                from,
                to,
                start: now,
                frame_time: now,
                paused_at: None,
            });
        }
    }

    pub(super) fn frame(
        &self,
        geometry: SidebarGeometry,
        outline_measured: bool,
        sidebar_focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<DisclosureFrame> {
        let mut active = self.motion.borrow_mut();
        let motion = active.as_mut()?;
        if cx.reduce_motion()
            || !window.is_visible()
            || motion.geometry != geometry
            || (!outline_measured && motion.target == DisclosureTarget::Outline)
            || (motion.paused_at.is_none()
                && window.last_input_was_keyboard()
                && sidebar_focus.contains_focused(window, cx)
                && !motion.trigger.is_focused(window))
        {
            active.take();
            return None;
        }
        motion.frame_time = cx.background_executor().now();
        let Some(height) = motion.height(motion.frame_time) else {
            active.take();
            return None;
        };
        if motion.paused_at.is_none() {
            window.request_animation_frame();
        }
        Some(DisclosureFrame {
            target: motion.target.clone(),
            height,
            extent: motion.extent,
        })
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn is_animating(&self) -> bool {
        self.motion.borrow().is_some()
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::workspace_motion::LAYOUT_DURATION;
    use crate::{Library, Root, initialize_app};
    use gpui::{
        AppContext, KeyUpEvent, Keystroke, Modifiers, MouseButton, TestAppContext,
        VisualTestContext, point,
    };
    use std::{fs, time::Duration};

    fn advance(cx: &mut VisualTestContext, duration: Duration) {
        cx.executor().advance_clock(duration);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        // Flush pending foreground work and draw it: the cached
        // file-tree pane repaints its clipped rows on the flushed
        // frame, which is the frame debug_bounds below reads.
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
    }

    #[gpui::test]
    fn folder_disclosure_preserves_pointer_targets_focus_and_scroll_range(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        fs::create_dir_all(root.join("chapters/sections")).unwrap();
        fs::write(root.join("chapters/sections/abstract.tex"), "The abstract").unwrap();
        fs::write(root.join("chapters/sections/notes.tex"), "Notes").unwrap();
        fs::write(root.join("z-following.tex"), "Following file").unwrap();
        fs::create_dir(root.join("z-many")).unwrap();
        for index in 0..80 {
            fs::write(root.join(format!("z-many/{index:03}.tex")), "Nested file").unwrap();
        }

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
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.selection
                    .as_mut()
                    .unwrap()
                    .expanded_folders
                    .remove("z-many");
                cx.notify();
            });
        });
        cx.refresh().unwrap();

        let folder = cx.debug_bounds("tree/chapters/sections").unwrap();
        let following = cx.debug_bounds("tree/z-following.tex").unwrap();
        let workspace = cx.debug_bounds("workspace-resize").unwrap();
        let path = SharedString::from("chapters/sections");
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                let focus = view
                    .selection
                    .as_ref()
                    .unwrap()
                    .sidebar_disclosure
                    .folder_focus(&path, cx);
                window.focus(&focus.trigger, cx);
                window.focus_next(cx);
                assert!(
                    crate::folder_contains_focused(
                        view.selection.as_ref().unwrap(),
                        path.as_ref(),
                        window,
                        cx,
                    ),
                    "focused={:?} trigger={:?}",
                    window.focused(cx),
                    focus.trigger,
                );
                view.toggle_folder(&path, folder.bottom(), window, cx);
                assert!(focus.trigger.is_focused(window));
            });
        });
        cx.refresh().unwrap();
        let closing_start = cx.debug_bounds("tree/z-following.tex").unwrap();
        assert!((closing_start.top() - following.top()).abs() <= px(1.));
        cx.update(|window, _| {
            let nodes = gpui::base::test_support::snapshots(window);
            assert!(
                !nodes
                    .iter()
                    .any(|node| node.label() == Some("Open chapters/sections/abstract.tex"))
            );
        });

        advance(cx, LAYOUT_DURATION / 2);
        let midway = cx.debug_bounds("tree/z-following.tex").unwrap();
        assert!(midway.top() < closing_start.top());
        cx.simulate_click(folder.center(), Modifiers::none());
        cx.refresh().unwrap();
        let reversed = cx.debug_bounds("tree/z-following.tex").unwrap();
        assert!((reversed.top() - midway.top()).abs() <= px(1.));

        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let library = library.read(app);
            let selection = library.selection.as_ref().unwrap();
            assert!(!selection.sidebar_disclosure.is_animating());
            assert!(crate::folder_contains_focused(
                selection,
                path.as_ref(),
                window,
                app,
            ));
        });
        cx.simulate_keystrokes("tab enter");
        cx.refresh().unwrap();
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.update(|_, app| {
            assert!(library.read(app).entry_menu.is_some());
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();

        cx.simulate_click(folder.center(), Modifiers::none());
        cx.refresh().unwrap();
        advance(cx, LAYOUT_DURATION / 2);
        let changing_row = cx.debug_bounds("tree/z-following.tex").unwrap();
        let hit = point(changing_row.center().x, changing_row.bottom() - px(6.));
        cx.simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
        advance(cx, LAYOUT_DURATION);
        assert_eq!(
            cx.debug_bounds("tree/z-following.tex").unwrap(),
            changing_row
        );
        cx.simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            assert_eq!(
                library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .file
                    .as_deref(),
                Some("z-following.tex")
            );
        });
        advance(cx, LAYOUT_DURATION);
        assert_eq!(cx.debug_bounds("workspace-resize").unwrap(), workspace);

        let large_folder = cx.debug_bounds("tree/z-many").unwrap();
        let limit = cx.update(|_, app| library.read(app).file_tree_scroll(app).bounds.bottom())
            - large_folder.bottom();
        assert!(limit > px(0.));
        cx.simulate_click(large_folder.center(), Modifiers::none());
        cx.refresh().unwrap();
        advance(cx, LAYOUT_DURATION / 2);
        // The flattened list has no per-folder container: the
        // animation extent is where the following row sits.
        let animated_height =
            cx.debug_bounds("tree/main.tex").unwrap().top() - large_folder.bottom();
        assert!(animated_height > px(0.) && animated_height < limit);
        advance(cx, LAYOUT_DURATION);
        let intrinsic_height =
            cx.update(|_, app| library.read(app).file_tree_scroll(app).max_offset.y);
        assert!(intrinsic_height > limit * 3.);
        cx.update(|_, app| {
            assert!(library.read(app).file_tree_scroll(app).max_offset.y > limit * 2.);
            app.set_reduce_motion(true);
        });
        cx.simulate_click(large_folder.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("tree/z-many/000.tex").is_none());
    }
}
