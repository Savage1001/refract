use super::{Library, Palette, Selection};
use gpui::{
    App, Context, DragMoveEvent, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Render,
    TestSupportExt as _, Window, div, prelude::*, px, rgb, svg,
};
use gpui_component::tooltip::Tooltip;
use refract_native::workspace_layout::{
    Divider, Pane, PaneSettings, PaneVisibility, WorkspaceLayout,
};
use std::{cell::Cell, time::Instant};

/// Eased hover/focus/drag highlight for a vertical divider: the strip
/// fades from transparent through `selection` to `focus` over
/// `workspace_motion::LAYOUT_DURATION`, mirroring the chat grab pill.
/// Interior cells because dividers render from `&Library`.
pub(super) struct DividerGlow {
    hovered: Cell<bool>,
    active: Cell<bool>,
    mix: Cell<f32>,
    from: Cell<f32>,
    start: Cell<Option<Instant>>,
}

impl DividerGlow {
    pub(super) fn new() -> Self {
        Self {
            hovered: Cell::new(false),
            active: Cell::new(false),
            mix: Cell::new(0.),
            from: Cell::new(0.),
            start: Cell::new(None),
        }
    }

    /// Current highlight mix (0 resting → 1 highlighted), advancing the
    /// eased transition on the executor clock and requesting the next
    /// frame while it runs.
    fn current(&self, highlighted: bool, window: &Window, cx: &App) -> f32 {
        let now = cx.background_executor().now();
        if highlighted != self.active.get() {
            self.active.set(highlighted);
            self.from.set(self.mix.get());
            self.start
                .set(if cx.reduce_motion() { None } else { Some(now) });
            if cx.reduce_motion() {
                self.mix.set(if highlighted { 1. } else { 0. });
            }
        }
        if let Some(start) = self.start.get() {
            let target = if highlighted { 1. } else { 0. };
            if cx.reduce_motion() {
                self.start.set(None);
                self.mix.set(target);
            } else if let Some(progress) = super::workspace_motion::layout_progress(start, now) {
                if window.is_visible() {
                    window.request_animation_frame();
                }
                let from = self.from.get();
                self.mix.set(from + (target - from) * progress);
            } else {
                self.start.set(None);
                self.mix.set(target);
            }
        }
        self.mix.get()
    }
}

pub(super) struct DividerDrag {
    divider: Divider,
    origin: Pixels,
    length: f32,
}

pub(super) struct DividerGhost;

impl Render for DividerGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

impl Library {
    pub(super) fn displayed_panes(&self, selection: &Selection, width: f32) -> PaneVisibility {
        let mut visible = self.workspace_layout.visible(width);
        if selection.tool.is_some() {
            visible.preview = false;
            if WorkspaceLayout::compact(width) || selection.expanded_tools() {
                visible.editor = false;
                visible.agent = false;
            }
        }
        visible
    }

    pub(super) fn pdf_is_visible(&self, window: &Window) -> bool {
        self.is_active_tab()
            && self.selection.as_ref().is_some_and(|selection| {
                self.displayed_panes(selection, f32::from(window.viewport_size().width))
                    .preview
            })
    }

    fn save_panes(&mut self, previous: PaneSettings, cx: &mut Context<Self>) {
        let current = self.workspace_layout.settings();
        if current != previous
            && let Some(selection) = &self.selection
        {
            let path = self
                .profile
                .project_workspace_layout_file(&selection.project.id);
            self.persistence.enqueue(
                cx,
                path.clone(),
                "Couldn’t save the visible workspace panes.",
                move || current.save(&path),
                |_, _| {},
                |library, cx, message| library.note_persistence_error(message, cx),
            );
        }
    }

    fn toggle_workspace_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let width = f32::from(window.viewport_size().width);
        let displayed = self.displayed_panes(selection, width);
        let previous = self.workspace_layout.settings();
        self.close_workspace_tools(cx);
        self.workspace_layout.toggle(pane, width, displayed);
        self.save_panes(previous, cx);
        self.sync_pdf_visibility(window, cx);
        cx.notify();
    }

    pub(super) fn reveal_workspace_pane(
        &mut self,
        pane: Pane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let width = f32::from(window.viewport_size().width);
        let displayed = self.displayed_panes(selection, width);
        if !displayed.contains(pane) {
            let previous = self.workspace_layout.settings();
            self.close_workspace_tools(cx);
            self.workspace_layout.reveal(pane, width);
            self.save_panes(previous, cx);
            self.sync_pdf_visibility(window, cx);
            if pane == Pane::Preview && WorkspaceLayout::compact(width) {
                window.focus(&self.preview_pane_focus, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn expand_workspace_chat(
        &mut self,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.workspace_layout.settings();
        self.close_workspace_tools(cx);
        self.workspace_layout.expand_chat(expanded);
        self.save_panes(previous, cx);
        self.sync_pdf_visibility(window, cx);
        cx.notify();
    }

    pub(super) fn workspace_actions(
        &self,
        width: f32,
        palette: Palette,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let Some(selection) = &self.selection else {
            return div();
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .child(self.workspace_tools_button(selection, palette, cx))
            .child(self.export_project_button(palette, cx))
            .child(self.workspace_pane_buttons(
                self.displayed_panes(selection, width),
                WorkspaceLayout::compact(width),
                palette,
                cx,
            ))
    }

    fn workspace_pane_buttons(
        &self,
        visible: PaneVisibility,
        compact: bool,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .gap(px(2.))
            .p(px(1.))
            .rounded(px(5.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .children(
                [
                    (
                        Pane::Agent,
                        "pane-agent",
                        "Agent",
                        "refract/agent.svg",
                        visible.agent,
                    ),
                    (
                        Pane::Editor,
                        "pane-editor",
                        "Editor",
                        "refract/editor.svg",
                        visible.editor,
                    ),
                    (
                        Pane::Preview,
                        "pane-preview",
                        "Preview",
                        "refract/preview.svg",
                        visible.preview,
                    ),
                ]
                .into_iter()
                .map(|(pane, id, label, icon, active)| {
                    let tip = match (pane, active, compact) {
                        (Pane::Agent, true, _) => "Hide agent",
                        (Pane::Agent, false, _) => "Show agent",
                        (Pane::Editor, true, _) => "Hide editor",
                        (Pane::Editor, false, _) => "Show editor",
                        (Pane::Preview, true, true) => "Return to writing",
                        (Pane::Preview, true, false) => "Hide preview",
                        (Pane::Preview, false, _) => "Show preview",
                    };
                    div()
                        .id(id)
                        .test_support()
                        .role(gpui::Role::Button)
                        .aria_label(tip)
                        .aria_toggled(if active {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        })
                        .debug_selector(|| id.to_owned())
                        .tab_index(3)
                        .when(pane == Pane::Preview, |button| {
                            button.track_focus(&self.preview_pane_focus)
                        })
                        .h(px(26.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .when(compact, |button| button.w(px(28.)))
                        .child(
                            svg()
                                .path(icon)
                                .size(px(16.))
                                .text_color(rgb(palette.muted)),
                        )
                        .when(!compact, |button| button.px(px(6.)).child(label))
                        .when(active, |button| button.bg(rgb(palette.selection)))
                        .hover(move |style| style.bg(rgb(palette.hover)))
                        .focus(move |style| style.border_1().border_color(rgb(palette.focus)))
                        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.toggle_workspace_pane(pane, window, cx);
                        }))
                }),
            )
    }

    pub(super) fn sidebar_collapse_button(
        &self,
        openness: f32,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.workspace_layout.sidebar_collapsed;
        let label = if collapsed {
            "Expand sidebar"
        } else {
            "Collapse sidebar"
        };
        div()
            .id("collapse-sidebar")
            .role(gpui::Role::Button)
            .aria_label(label)
            .aria_expanded(!collapsed)
            .debug_selector(|| "collapse-sidebar".to_owned())
            .track_focus(&self.sidebar_collapse_focus)
            .size(px(28.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .cursor_pointer()
            .child(
                svg()
                    .path("refract/menu.svg")
                    .size(px(18. * (0.86 + 0.14 * openness)))
                    .text_color(rgb(palette.muted)),
            )
            .hover(move |style| style.bg(rgb(palette.selection)))
            .focus(move |style| style.border_1().border_color(rgb(palette.focus)))
            .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
            .on_click(cx.listener(|view, _, window, cx| view.toggle_sidebar(window, cx)))
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = f32::from(window.viewport_size().width);
        let from = self.workspace_layout.sidebar_width(viewport);
        let collapsed = !self.workspace_layout.sidebar_collapsed;
        self.workspace_layout.sidebar_collapsed = collapsed;
        if let Some(selection) = &self.selection {
            let previous = selection.sidebar_slide.take();
            if !cx.reduce_motion() && window.is_visible() {
                selection.sidebar_slide.set(Some(super::SidebarSlide::new(
                    previous,
                    viewport,
                    from,
                    self.workspace_layout.sidebar_width(viewport),
                    cx,
                )));
            }
        }
        if !collapsed {
            self.refresh_file_thumbnails(window, cx);
        }
        if collapsed {
            self.settle_sidebar_disclosure(cx);
            if self.sidebar_body_focus.contains_focused(window, cx)
                || self.sidebar_resize_focus.is_focused(window)
                || self.home_focus.is_focused(window)
            {
                window.focus(&self.sidebar_collapse_focus, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn workspace_divider(
        &self,
        divider: Divider,
        length: f32,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (id, label) = match divider {
            Divider::Sidebar => ("sidebar-resize", "Resize sidebar"),
            Divider::Editor => ("workspace-resize", "Resize editor and PDF"),
            Divider::Chat => ("chat-resize", "Resize chat"),
        };
        let horizontal = divider == Divider::Chat;
        let chat_highlighted = horizontal && self.chat_divider_highlighted(window);
        // Vertical dividers share the chat grab pill's eased highlight:
        // the strip fades selection → focus over LAYOUT_DURATION on
        // hover, keyboard focus, or an active drag of this divider.
        let glow = match divider {
            Divider::Sidebar => Some(self.sidebar_glow.clone()),
            Divider::Editor => Some(self.editor_glow.clone()),
            Divider::Chat => None,
        };
        let glow_mix = glow.as_ref().map_or(0., |glow| {
            let focused = divider == Divider::Sidebar
                && window.last_input_was_keyboard()
                && self.sidebar_resize_focus.is_focused(window);
            let dragging = self
                .divider_drag
                .as_ref()
                .is_some_and(|drag| drag.divider == divider);
            glow.current(glow.hovered.get() || focused || dragging, window, cx)
        });
        div()
            .id(id)
            .debug_selector(|| id.to_owned())
            .tab_index(4)
            .when(divider == Divider::Sidebar, |handle| {
                handle.track_focus(&self.sidebar_resize_focus)
            })
            .flex_none()
            .when(horizontal, |handle| {
                handle
                    .track_focus(&self.chat_resize_focus)
                    .absolute()
                    .top(px(-5.))
                    .left(gpui::relative(0.25))
                    .right(gpui::relative(0.25))
                    .h(px(18.))
                    .cursor_row_resize()
                    .group(id)
                    .child(
                        div()
                            .absolute()
                            .top(px(8.))
                            .left(gpui::relative(0.5))
                            .ml(px(-23.))
                            .w(px(46.))
                            .h(px(2.))
                            .rounded(px(2.))
                            .bg(rgb(if chat_highlighted {
                                palette.focus
                            } else {
                                palette.input_border
                            }))
                            .group_hover(id, move |style| style.bg(rgb(palette.focus))),
                    )
            })
            .when(!horizontal, |handle| {
                let mut handle = handle
                    .w(px(6.))
                    .h_full()
                    .mx(px(-3.))
                    .cursor_col_resize()
                    .bg(rgb(crate::palette::mix_color(
                        palette.selection,
                        palette.focus,
                        glow_mix,
                    ))
                    .opacity(glow_mix));
                if divider == Divider::Editor {
                    // The editor divider has no tracked focus handle
                    // (unlike the sidebar divider, whose focus the
                    // glow samples), so keyboard focus must come from
                    // the framework focus style the glow rewrite
                    // dropped: focus alone, with no hover or drag,
                    // still has to show the strip.
                    handle =
                        handle.focus_visible(move |style| style.opacity(1.).bg(rgb(palette.focus)));
                }
                if let Some(glow) = glow {
                    handle = handle.on_hover(cx.listener(move |_, hovered: &bool, _, cx| {
                        glow.hovered.set(*hovered);
                        cx.notify();
                    }));
                }
                handle
            })
            .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                    view.begin_divider_drag(
                        divider,
                        if horizontal {
                            event.position.y
                        } else {
                            event.position.x
                        },
                        length,
                        cx,
                    );
                }),
            )
            .on_drag(DividerGhost, |_, _, _, cx| cx.new(|_| DividerGhost))
            .on_drag_move(cx.listener(
                move |view, event: &DragMoveEvent<DividerGhost>, window, cx| {
                    let position = if horizontal {
                        event.event.position.y
                    } else {
                        event.event.position.x
                    };
                    view.drag_divider_to(divider, position, window, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| view.end_divider_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| view.end_divider_drag(cx)),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                let delta = match (horizontal, event.keystroke.key.as_str()) {
                    (false, "left") | (true, "down") => -10.,
                    (false, "right") | (true, "up") => 10.,
                    _ => return,
                };
                view.nudge_divider(divider, delta, length, window, cx);
                cx.stop_propagation();
            }))
    }

    pub(super) fn begin_divider_drag(
        &mut self,
        divider: Divider,
        origin: Pixels,
        length: f32,
        cx: &mut Context<Self>,
    ) {
        self.divider_drag = Some(DividerDrag {
            divider,
            origin,
            length,
        });
        // Every divider's highlight samples `divider_drag` at render
        // time (the chat grab pill and the vertical divider glow), so
        // starting a drag must re-render for the highlight to appear
        // before the first drag move.
        cx.notify();
    }

    pub(super) fn drag_divider_to(
        &mut self,
        divider: Divider,
        position: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(drag) = &self.divider_drag
            && drag.divider == divider
        {
            let horizontal = divider == Divider::Chat;
            let viewport = window.viewport_size();
            let (delta, extent) = if horizontal {
                (
                    drag.origin - position,
                    self.workspace_viewport_height(window),
                )
            } else {
                (position - drag.origin, viewport.width)
            };
            let target = drag.length + f32::from(delta);
            self.workspace_layout
                .resize(divider, target, f32::from(extent));
            cx.notify();
        }
    }

    pub(super) fn end_divider_drag(&mut self, cx: &mut Context<Self>) {
        // Re-render on release for every divider: without it a
        // vertical divider released outside its strip keeps the
        // drag highlight until some unrelated change re-renders.
        if self.divider_drag.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn nudge_divider(
        &mut self,
        divider: Divider,
        delta: f32,
        length: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let horizontal = divider == Divider::Chat;
        let viewport = window.viewport_size();
        let extent = if horizontal {
            self.workspace_viewport_height(window)
        } else {
            viewport.width
        };
        self.workspace_layout
            .resize(divider, length + delta, f32::from(extent));
        cx.notify();
    }

    pub(super) fn chat_divider_highlighted(&self, window: &Window) -> bool {
        (window.last_input_was_keyboard() && self.chat_resize_focus.is_focused(window))
            || self
                .divider_drag
                .as_ref()
                .is_some_and(|drag| drag.divider == Divider::Chat)
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app};
    use gpui::{Hsla, KeyUpEvent, Keystroke, Modifiers, Point, TestAppContext, point};
    use refract_native::create_project;
    use std::time::Duration;

    fn top_opaque_quad_at(window: &Window, target: Point<Pixels>) -> Option<Hsla> {
        let sample = target.scale(window.scale_factor());
        window
            .painted_quads()
            .into_iter()
            .filter(|quad| {
                quad.bounds.contains(&sample) && quad.content_mask.bounds.contains(&sample)
            })
            .filter_map(|quad| Some((quad.order, quad.background.as_solid()?)))
            .filter(|(_, color)| color.a == 1.)
            .max_by_key(|(order, _)| *order)
            .map(|(_, color)| color)
    }

    #[gpui::test]
    fn resizes_the_split_with_pointer_and_keyboard_and_switches_preview(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let layout_file = refract_native::profile_path::Profile::new(profile.path())
            .project_workspace_layout_file(&project.id);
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
        let home = cx.debug_bounds("workspace-home").unwrap();
        let logo = cx.debug_bounds("workspace-home-logo").unwrap();
        let collapse = cx.debug_bounds("collapse-sidebar").unwrap();
        assert_eq!(logo.left(), px(18.));
        assert_eq!(logo.top(), px(18.));
        assert_eq!(logo.left() - home.left(), px(8.));
        assert_eq!(logo.top() - home.top(), px(6.));
        assert_eq!(home.bottom() - logo.bottom(), px(6.));
        assert_eq!(home.center().y, collapse.center().y);
        assert!(home.right() < collapse.left());

        cx.update(|window, app| window.simulate_mouse_move(home.center(), app));
        cx.refresh().unwrap();
        cx.update(|window, app| {
            // Sample the padded edge below the title bar, where the sidebar
            // background previously painted over the hover highlight.
            let sample = point(home.center().x, home.bottom() - px(3.));
            assert_eq!(
                top_opaque_quad_at(window, sample),
                Some(rgb(Palette::for_theme(app).selection).into())
            );
        });

        let divider_bounds = cx.debug_bounds("workspace-resize").unwrap();
        for id in ["sidebar-resize", "workspace-resize"] {
            let bounds = cx.debug_bounds(id).unwrap();
            let sample = point(bounds.left() + px(1.), bounds.center().y);
            for hovered in [true, false] {
                let position = if hovered { sample } else { home.center() };
                cx.update(|window, app| window.simulate_mouse_move(position, app));
                cx.refresh().unwrap();
                cx.executor().advance_clock(Duration::from_millis(200));
                cx.update(|window, app| window.simulate_next_frame(app));
                cx.refresh().unwrap();
                cx.update(|window, app| {
                    assert_eq!(
                        top_opaque_quad_at(window, sample)
                            == Some(rgb(Palette::for_theme(app).focus).into()),
                        hovered,
                        "{id} highlight"
                    );
                });
            }
        }
        for id in ["sidebar-resize", "workspace-resize"] {
            let start = cx.debug_bounds(id).unwrap().center();
            cx.update(|window, app| window.simulate_mouse_move(start, app));
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            for offset in [12., 30., 0.] {
                cx.simulate_mouse_move(
                    point(start.x + px(offset), start.y),
                    MouseButton::Left,
                    Modifiers::none(),
                );
            }
            cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::none());
            cx.update(|window, app| window.simulate_mouse_move(home.center(), app));
            cx.refresh().unwrap();
            cx.executor().advance_clock(Duration::from_millis(220));
            cx.update(|window, app| window.simulate_next_frame(app));
            cx.refresh().unwrap();
            let bounds = cx.debug_bounds(id).unwrap();
            cx.update(|window, app| {
                assert_ne!(
                    top_opaque_quad_at(window, point(bounds.left() + px(1.), bounds.center().y)),
                    Some(rgb(Palette::for_theme(app).focus).into()),
                    "{id} after drag"
                );
            });
        }
        let divider = divider_bounds.center();
        cx.update(|window, app| {
            let sample = point(divider_bounds.left() + px(1.), divider.y);
            assert_ne!(
                top_opaque_quad_at(window, sample),
                Some(rgb(Palette::for_theme(app).focus).into()),
                "unfocused editor divider"
            );
        });
        let across = |offset| point(divider.x + px(offset), divider.y);
        cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(across(15.), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(across(80.), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(across(80.), MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let shifted = cx.debug_bounds("workspace-resize").unwrap().center();
        assert_eq!(shifted.x - divider.x, px(80.));
        cx.simulate_click(shifted, Modifiers::none());
        cx.update(|window, app| window.simulate_mouse_move(home.center(), app));
        cx.simulate_keystrokes("left");
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("workspace-resize").unwrap().center().x,
            shifted.x - px(10.)
        );

        // After a keyboard nudge, focus alone must highlight the strip.
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let divider_bounds = cx.debug_bounds("workspace-resize").unwrap();
        cx.update(|window, app| {
            // The preview pane paints after the editor divider starting at
            // `divider_bounds.center().x`, so its `border_l_1` (`palette.border`)
            // covers the center seam while the left half (`[left, center.x)`)
            // remains uncovered.
            let sample = point(divider_bounds.left() + px(1.), divider_bounds.center().y);
            assert_eq!(
                top_opaque_quad_at(window, sample),
                Some(rgb(Palette::for_theme(app).focus).into()),
                "focused editor divider"
            );
        });

        let preview = cx.debug_bounds("pane-preview").unwrap().center();
        cx.update(|window, app| window.simulate_mouse_move(preview, app));
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let palette = Palette::for_theme(app);
            assert_ne!(palette.hover, palette.selection);
            assert_eq!(
                top_opaque_quad_at(window, preview),
                Some(rgb(palette.hover).into())
            );
        });
        cx.simulate_click(preview, Modifiers::none());
        cx.update(|window, app| assert!(!library.read(app).pdf_is_visible(window)));
        assert!(!PaneVisibility::read(&layout_file).preview);
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        cx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        cx.update(|window, app| assert!(library.read(app).pdf_is_visible(window)));

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                window.focus(&view.sidebar_resize_focus, cx);
                view.toggle_sidebar(window, cx);
                assert!(view.sidebar_collapse_focus.is_focused(window));
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("sidebar-resize").is_none());
        assert!(cx.debug_bounds("outline-toggle").is_none());
        let collapse = cx.debug_bounds("collapse-sidebar").unwrap().center();
        cx.simulate_click(collapse, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("sidebar-resize").is_some());
    }
}
