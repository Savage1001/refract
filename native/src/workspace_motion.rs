use super::{Selection, WorkspaceTool};
use gpui::{App, FocusHandle, Window, base::animation::cubic_bezier};
use refract_native::workspace_layout::PaneVisibility;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

pub(super) const LAYOUT_DURATION: Duration = Duration::from_millis(200);
const ENTRY_OPACITY: f32 = 0.82;

pub(super) fn layout_ease(progress: f32) -> f32 {
    cubic_bezier(0.2, 0.7, 0.2, 1.0)(progress)
}

pub(super) fn layout_progress(start: Instant, now: Instant) -> Option<f32> {
    progress_over(start, now, LAYOUT_DURATION)
}

fn progress_over(start: Instant, now: Instant, duration: Duration) -> Option<f32> {
    let elapsed = now.saturating_duration_since(start);
    (elapsed < duration).then(|| layout_ease(elapsed.as_secs_f32() / duration.as_secs_f32()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PaneSizes {
    pub(super) left: f32,
    pub(super) editor: f32,
    pub(super) agent: f32,
    pub(super) agent_top: f32,
}

#[derive(Clone, Copy)]
struct PaneSlide {
    start: Instant,
    end: Instant,
    from: PaneSizes,
    to: PaneSizes,
}

impl PaneSlide {
    fn sample(self, now: Instant) -> Option<PaneSizes> {
        let progress = progress_over(self.start, now, self.end - self.start)?;
        let mix = |from, to| from + (to - from) * progress;
        Some(PaneSizes {
            left: mix(self.from.left, self.to.left),
            editor: mix(self.from.editor, self.to.editor),
            agent: mix(self.from.agent, self.to.agent),
            agent_top: mix(self.from.agent_top, self.to.agent_top),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct PaneTimeline {
    previous: Option<(PaneVisibility, PaneSizes, f32)>,
    slide: Option<PaneSlide>,
}

impl PaneTimeline {
    fn frame(
        &mut self,
        visible: PaneVisibility,
        target: PaneSizes,
        viewport_width: f32,
        now: Instant,
    ) -> Option<PaneSizes> {
        if let Some((previous, sizes, previous_width)) =
            self.previous.replace((visible, target, viewport_width))
        {
            if previous != visible {
                let current = self
                    .slide
                    .and_then(|slide| slide.sample(now).map(|sizes| (sizes, slide.end)));
                let (from, end) = current.map_or((sizes, now + LAYOUT_DURATION), |(from, end)| {
                    // A viewport resize can also change visibility at the compact breakpoint.
                    let end = if previous_width != viewport_width {
                        end
                    } else {
                        now + LAYOUT_DURATION
                    };
                    (from, end)
                });
                self.slide = (from != target).then_some(PaneSlide {
                    start: now,
                    end,
                    from,
                    to: target,
                });
            } else if sizes != target {
                // Keep the current geometry and deadline when the sidebar or viewport changes.
                self.slide = self.slide.and_then(|slide| {
                    let from = slide.sample(now)?;
                    (from != target).then_some(PaneSlide {
                        start: now,
                        end: slide.end,
                        from,
                        to: target,
                    })
                });
            }
        }
        let frame = self.slide.and_then(|slide| slide.sample(now));
        if frame.is_none() {
            self.slide = None;
        }
        frame
    }
}

#[derive(Clone, Copy)]
pub(super) struct SidebarSlide {
    start: Instant,
    from: f32,
    to: f32,
    viewport: f32,
}

impl SidebarSlide {
    pub(super) fn new(previous: Option<Self>, viewport: f32, from: f32, to: f32, cx: &App) -> Self {
        let start = cx.background_executor().now();
        let from = previous
            .and_then(|slide| slide.width(viewport, from, start))
            .unwrap_or(from);
        Self {
            start,
            from,
            to,
            viewport,
        }
    }

    fn width(self, viewport: f32, target: f32, now: Instant) -> Option<f32> {
        if self.viewport != viewport || self.to != target {
            return None;
        }
        let progress = layout_progress(self.start, now)?;
        Some(self.from + (self.to - self.from) * progress)
    }

    pub(super) fn frame(
        self,
        viewport: f32,
        target: f32,
        window: &Window,
        cx: &App,
    ) -> Option<f32> {
        if cx.reduce_motion() || !window.is_visible() {
            return None;
        }
        let width = self.width(viewport, target, cx.background_executor().now())?;
        window.request_animation_frame();
        Some(width)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Surface {
    Shell,
    Tools,
    PdfPages,
    ChatMessages,
}

#[derive(Clone, Copy)]
struct LayoutChange {
    focus_safe_surface: Option<Surface>,
}

#[derive(Clone, Copy)]
struct Fade {
    start: Instant,
    from: f32,
}

pub(super) struct LayoutFade {
    active: Cell<Option<Fade>>,
    initial_opacity: f32,
    pub(super) focus: FocusHandle,
}

impl LayoutFade {
    pub(super) fn new(cx: &App, initial_opacity: f32) -> Self {
        Self {
            active: Cell::default(),
            initial_opacity,
            focus: cx.focus_handle(),
        }
    }

    fn enabled(&self, window: &Window, cx: &App) -> bool {
        !cx.reduce_motion()
            && window.is_visible()
            && !(window.last_input_was_keyboard() && self.focus.contains_focused(window, cx))
    }

    pub(super) fn restart(&self, window: &Window, cx: &App) {
        let previous = self.active.take();
        if self.enabled(window, cx) {
            let now = cx.background_executor().now();
            let from = previous
                .and_then(|fade| fade.opacity(now))
                .unwrap_or(self.initial_opacity);
            self.active.set(Some(Fade { start: now, from }));
        }
    }

    pub(super) fn stop(&self) {
        self.active.set(None);
    }

    pub(super) fn frame(&self, window: &Window, cx: &App) -> Option<f32> {
        let fade = self.active.get()?;
        if self.enabled(window, cx)
            && let Some(opacity) = fade.opacity(cx.background_executor().now())
        {
            window.request_animation_frame();
            return Some(opacity);
        }
        self.stop();
        None
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn current_opacity(&self, cx: &App) -> Option<f32> {
        self.active.get()?.opacity(cx.background_executor().now())
    }
}

#[derive(Clone, Copy)]
struct WorkspaceFade {
    surface: Surface,
    fade: Fade,
}

impl Fade {
    fn opacity(self, now: Instant) -> Option<f32> {
        let progress = layout_progress(self.start, now)?;
        Some(self.from + (1.0 - self.from) * progress)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct WorkspaceOpacity(Option<(Surface, f32)>);

impl WorkspaceOpacity {
    pub(super) fn for_surface(self, surface: Surface) -> Option<f32> {
        self.0
            .filter(|(target, _)| *target == surface)
            .map(|(_, opacity)| opacity)
    }
}

#[derive(Clone, Copy, Default)]
struct Timeline(Option<WorkspaceFade>);

impl Timeline {
    fn frame(
        &mut self,
        now: Instant,
        layout: Option<LayoutChange>,
        entry: Option<Surface>,
        visible: impl Fn(Surface) -> bool,
        keyboard_focused: impl Fn(Surface) -> bool,
    ) -> WorkspaceOpacity {
        // A pane may already be hidden by the new layout. Its last opacity
        // still determines where an interrupting transition should start.
        let previous = self.0.filter(|fade| !keyboard_focused(fade.surface));
        let sampled = previous.and_then(|fade| fade.fade.opacity(now));
        let available = |surface| visible(surface) && !keyboard_focused(surface);
        self.0 = if let Some(layout) = layout {
            let surface = if keyboard_focused(Surface::Shell) {
                layout.focus_safe_surface
            } else {
                Some(Surface::Shell)
            };
            surface
                .filter(|&surface| available(surface))
                .map(|surface| WorkspaceFade {
                    surface,
                    fade: Fade {
                        start: now,
                        from: sampled.unwrap_or(ENTRY_OPACITY),
                    },
                })
        } else if sampled.is_some() && previous.is_some_and(|fade| visible(fade.surface)) {
            previous
        } else {
            entry
                .filter(|&surface| available(surface))
                .map(|surface| WorkspaceFade {
                    surface,
                    fade: Fade {
                        start: now,
                        from: ENTRY_OPACITY,
                    },
                })
        };
        WorkspaceOpacity(self.0.and_then(|fade| {
            fade.fade
                .opacity(now)
                .map(|opacity| (fade.surface, opacity))
        }))
    }
}

pub(super) struct WorkspaceMotion {
    timeline: Cell<Timeline>,
    panes: Cell<PaneTimeline>,
    layout: Cell<Option<LayoutChange>>,
    tools_entry: Cell<bool>,
    last_tools_expanded: Cell<Option<bool>>,
    pdf_seen: Cell<bool>,
    pub(super) shell_focus: FocusHandle,
    pub(super) tools_focus: FocusHandle,
    pub(super) pdf_focus: FocusHandle,
    pub(super) chat_messages_focus: FocusHandle,
}

impl WorkspaceMotion {
    pub(super) fn new(cx: &App) -> Self {
        Self {
            timeline: Cell::default(),
            panes: Cell::default(),
            layout: Cell::default(),
            tools_entry: Cell::default(),
            last_tools_expanded: Cell::default(),
            pdf_seen: Cell::default(),
            shell_focus: cx.focus_handle(),
            tools_focus: cx.focus_handle(),
            pdf_focus: cx.focus_handle(),
            chat_messages_focus: cx.focus_handle(),
        }
    }

    pub(super) fn pane_frame(
        &self,
        visible: PaneVisibility,
        target: PaneSizes,
        enabled: bool,
        window: &Window,
        cx: &App,
    ) -> Option<PaneSizes> {
        if !enabled || cx.reduce_motion() || !window.is_visible() {
            self.panes.set(PaneTimeline::default());
            return None;
        }
        let mut timeline = self.panes.get();
        let frame = timeline.frame(
            visible,
            target,
            f32::from(window.viewport_size().width),
            cx.background_executor().now(),
        );
        self.panes.set(timeline);
        if frame.is_some() {
            window.request_animation_frame();
        }
        frame
    }

    pub(super) fn request_layout(&self, focus_safe_surface: Option<Surface>) {
        self.layout.set(Some(LayoutChange { focus_safe_surface }));
    }

    pub(super) fn request_tools_entry(&self) {
        self.tools_entry.set(true);
    }

    pub(super) fn clear_tools_entry(&self) {
        self.tools_entry.set(false);
    }

    pub(super) fn frame(
        &self,
        selection: &Selection,
        panes: PaneVisibility,
        window: &Window,
        cx: &App,
    ) -> WorkspaceOpacity {
        let expanded = selection.tool.map(|_| selection.expanded_tools());
        let previous_expanded = self.last_tools_expanded.replace(expanded);
        let layout = self.layout.take().or_else(|| {
            (expanded.is_some() && previous_expanded.is_some() && expanded != previous_expanded)
                .then_some(LayoutChange {
                    focus_safe_surface: Some(Surface::Tools),
                })
        });
        let tools_ready = match selection.tool {
            Some(WorkspaceTool::ProjectInfo | WorkspaceTool::Logs) => true,
            Some(WorkspaceTool::Versions) => selection.versions.is_some(),
            Some(WorkspaceTool::Comments) => selection.comments.is_some(),
            None => false,
        };
        let pdf_ready = selection.build.preview.read(cx).has_document();
        let entry = if tools_ready && self.tools_entry.take() {
            Some(Surface::Tools)
        } else if panes.preview && pdf_ready && !self.pdf_seen.replace(true) {
            Some(Surface::PdfPages)
        } else {
            None
        };
        if cx.reduce_motion() || !window.is_visible() {
            self.timeline.set(Timeline::default());
            return WorkspaceOpacity::default();
        }
        let visible = |surface| match surface {
            Surface::Shell => true,
            Surface::Tools => selection.tool.is_some(),
            Surface::PdfPages => panes.preview && pdf_ready,
            Surface::ChatMessages => panes.agent,
        };
        let keyboard_focused = |surface| {
            let focus = match surface {
                Surface::Shell => &self.shell_focus,
                Surface::Tools => &self.tools_focus,
                Surface::PdfPages => &self.pdf_focus,
                Surface::ChatMessages => &self.chat_messages_focus,
            };
            window.last_input_was_keyboard() && focus.contains_focused(window, cx)
        };
        let mut timeline = self.timeline.get();
        let frame = timeline.frame(
            cx.background_executor().now(),
            layout,
            entry,
            visible,
            keyboard_focused,
        );
        self.timeline.set(timeline);
        if frame.0.is_some() {
            window.request_animation_frame();
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panes_reverse_and_retarget_from_the_current_geometry() {
        let mut timeline = PaneTimeline::default();
        let start = Instant::now();
        let wide = 1440.;
        let compact = 1100.;
        let both = PaneVisibility::default();
        let preview = PaneVisibility {
            editor: false,
            agent: false,
            ..both
        };
        let agent = PaneVisibility {
            editor: false,
            preview: false,
            ..both
        };
        let split = PaneSizes {
            left: 500.,
            editor: 400.,
            agent: 300.,
            agent_top: 0.,
        };
        let full_preview = PaneSizes {
            left: 0.,
            editor: 0.,
            agent: 0.,
            agent_top: 0.,
        };
        let full_agent = PaneSizes {
            left: 1000.,
            editor: 0.,
            agent: 700.,
            agent_top: 16.,
        };

        assert_eq!(timeline.frame(both, split, wide, start), None);
        assert_eq!(
            timeline.frame(preview, full_preview, wide, start),
            Some(split)
        );
        let middle = start + LAYOUT_DURATION / 2;
        let closing = timeline.frame(preview, full_preview, wide, middle).unwrap();
        assert!(closing.left > 0. && closing.left < split.left);
        assert!(closing.editor > 0. && closing.editor < split.editor);
        assert!(closing.agent > 0. && closing.agent < split.agent);
        assert_eq!(
            timeline.frame(agent, full_agent, wide, middle),
            Some(closing)
        );

        let reverse = middle + LAYOUT_DURATION / 2;
        let resized_agent = PaneSizes {
            left: 1100.,
            ..full_agent
        };
        let opening = timeline.frame(agent, full_agent, wide, reverse).unwrap();
        assert!(opening.left > closing.left && opening.left < resized_agent.left);
        assert!(opening.agent > closing.agent && opening.agent < full_agent.agent);
        assert_eq!(
            timeline.frame(agent, resized_agent, wide, reverse),
            Some(opening)
        );
        let mut retargeted = timeline;
        assert_eq!(
            retargeted.frame(preview, full_preview, compact, reverse),
            Some(opening)
        );
        assert_eq!(
            retargeted.frame(preview, full_preview, compact, middle + LAYOUT_DURATION),
            None
        );
        let later = reverse + LAYOUT_DURATION / 4;
        let resized = timeline.frame(agent, resized_agent, wide, later).unwrap();
        assert!(resized.left > opening.left);
        assert_eq!(timeline.frame(both, split, wide, later), Some(resized));
        assert_eq!(
            timeline.frame(both, split, wide, later + LAYOUT_DURATION),
            None
        );
    }

    #[test]
    fn workspace_layout_takes_over_a_pdf_fade_at_its_current_opacity() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        let shown = |_| true;
        let no_focus = |_| false;
        let motion = timeline.frame(start, None, Some(Surface::PdfPages), shown, no_focus);
        assert_eq!(motion.for_surface(Surface::PdfPages), Some(ENTRY_OPACITY));
        let halfway = start + LAYOUT_DURATION / 2;
        let motion = timeline.frame(halfway, None, None, shown, no_focus);
        let pdf_opacity = motion.for_surface(Surface::PdfPages).unwrap();
        assert!(pdf_opacity > ENTRY_OPACITY && pdf_opacity < 1.0);

        let layout = LayoutChange {
            focus_safe_surface: None,
        };
        let motion = timeline.frame(
            halfway,
            Some(layout),
            None,
            |surface| surface != Surface::PdfPages,
            no_focus,
        );
        assert_eq!(motion.for_surface(Surface::Shell), Some(pdf_opacity));
        assert_eq!(motion.for_surface(Surface::PdfPages), None);
        let motion = timeline.frame(halfway + LAYOUT_DURATION, None, None, shown, no_focus);
        assert!(motion.0.is_none());
    }

    #[test]
    fn delayed_tools_entry_yields_to_layout_and_keyboard_focus_protects_the_active_surface() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        let layout = LayoutChange {
            focus_safe_surface: Some(Surface::Tools),
        };
        let shown = |_| true;
        let no_focus = |_| false;
        timeline.frame(start, Some(layout), None, shown, no_focus);
        let halfway = start + LAYOUT_DURATION / 2;
        let motion = timeline.frame(halfway, None, Some(Surface::Tools), shown, no_focus);
        assert!(motion.for_surface(Surface::Shell).unwrap() > ENTRY_OPACITY);
        assert_eq!(motion.for_surface(Surface::Tools), None);

        let focus_in_tabs = |surface| surface == Surface::Shell;
        let motion = timeline.frame(halfway, Some(layout), None, shown, focus_in_tabs);
        assert_eq!(motion.for_surface(Surface::Shell), None);
        assert_eq!(motion.for_surface(Surface::Tools), Some(ENTRY_OPACITY));
        let motion = timeline.frame(halfway, None, None, shown, |surface| {
            matches!(surface, Surface::Shell | Surface::Tools)
        });
        assert!(motion.0.is_none());
        let motion = timeline.frame(halfway, None, None, shown, no_focus);
        assert!(motion.0.is_none());
    }

    #[cfg(feature = "ui-tests")]
    #[gpui::test]
    fn sidebar_reverses_in_place_and_settles_when_motion_is_disabled(
        cx: &mut gpui::TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use crate::{Library, Root, initialize_app};
        use gpui::{AppContext, Modifiers, px};

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.update(|window, app| {
            library
                .unwrap()
                .update(app, |view, cx| view.open_project(project, window, cx))
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let initial = cx.debug_bounds("project-sidebar-body").unwrap().size.width;

        let button = cx.debug_bounds("collapse-sidebar").unwrap().center();
        cx.simulate_click(button, Modifiers::none());
        cx.refresh().unwrap();
        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let halfway = cx.debug_bounds("project-sidebar-body").unwrap().size.width;
        assert!(halfway > px(56.) && halfway < initial);

        let button = cx.debug_bounds("collapse-sidebar").unwrap().center();
        cx.simulate_click(button, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-sidebar-body").unwrap().size.width,
            halfway
        );

        cx.update(|_, app| app.set_reduce_motion(true));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-sidebar-body").unwrap().size.width,
            initial
        );
    }

    #[cfg(feature = "ui-tests")]
    #[gpui::test]
    fn switching_preview_keeps_workspace_opaque_and_preserves_editor_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use crate::{Library, Root, initialize_app};
        use gpui::{AppContext, Focusable, Modifiers};

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx))
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let preview_button = cx.debug_bounds("pane-preview").unwrap().center();
        cx.simulate_click(preview_button, Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(!view.pdf_is_visible(window));
            let motion = &view.selection.as_ref().unwrap().workspace_motion;
            assert!(motion.timeline.get().0.is_none());
            let shell_focus = motion.shell_focus.clone();
            let focus = view.active_editor().unwrap().read(app).focus_handle(app);
            window.focus(&focus, app);
            assert!(shell_focus.contains_focused(window, app));
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let view = library.read(app);
            let motion = &view.selection.as_ref().unwrap().workspace_motion;
            let focus = view.active_editor().unwrap().read(app).focus_handle(app);
            assert!(focus.is_focused(window));
            assert!(motion.timeline.get().0.is_none());
            app.set_reduce_motion(true);
        });

        cx.simulate_click(preview_button, Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.pdf_is_visible(window));
            assert!(
                view.selection
                    .as_ref()
                    .unwrap()
                    .workspace_motion
                    .timeline
                    .get()
                    .0
                    .is_none()
            );
        });
    }
}
