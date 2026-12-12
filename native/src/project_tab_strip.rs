use crate::{
    Palette,
    editor_find_view::{FindNext, FindPrevious, OpenFind},
    project_tabs::ProjectTabs,
};
use gpui::{
    AccessibleAction, Animation, AnimationExt as _, ClickEvent, Context, Div, FocusHandle,
    FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role, ScrollEvent, SharedString,
    Stateful, Window, div, point, prelude::*, px, rgb, svg, transparent_black,
};
use gpui_component::{
    Icon,
    menu::{ContextMenuExt, PopupMenuItem},
    scroll::ScrollbarAxis,
    tooltip::Tooltip,
};
use std::cell::Cell;

mod drag_view;
pub(super) use drag_view::TabDrag;
use drag_view::{DragFrame, drag_events, tab_shift};

pub(super) const PROJECT_TAB_STRIP_HEIGHT: f32 =
    refract_native::workspace_layout::WORKSPACE_HEADER_HEIGHT;
const TAB_GAP: gpui::Pixels = px(2.);

pub(super) fn project_tab_strip(
    tabs: &ProjectTabs,
    window: &Window,
    palette: Palette,
    cx: &mut Context<ProjectTabs>,
) -> Stateful<Div> {
    let enabled = tabs.can_switch();
    let drag = DragFrame::new(tabs, window, cx);
    let dragging = drag.as_ref().is_some_and(DragFrame::dragging);
    let animate = !cx.reduce_motion() && window.is_visible();
    let now = cx.background_executor().now();
    let home_selected = tabs.active.is_none();
    let width = f32::from(window.viewport_size().width);
    let focused_project = tabs.projects.iter().enumerate().find_map(|(index, tab)| {
        let close_focused = tab.close_focus.is_focused(window);
        (close_focused || tab.focus.is_focused(window)).then_some((index, close_focused))
    });
    // The roving tab stop sits on the selected tab, or on the first tab
    // while Home is showing so the tab list stays reachable by Tab.
    // Only the selected tab's close button is in the tab order.
    let roving_tab_id = tabs
        .projects
        .iter()
        .find(|tab| Some(&tab.id) == tabs.active.as_ref())
        .or_else(|| tabs.projects.first())
        .map(|tab| tab.id.clone());
    let scroll = tabs.scroll.clone();
    let projects = div()
        .on_children_prepainted(move |_, window, app| {
            let last_focus =
                window.use_keyed_state("project-tab-list-focus", app, |_, _| Cell::new(None));
            if dragging {
                // Drag auto-scroll moves the strip without changing the
                // focused tab's unscrolled bounds, so the stored state
                // would still compare equal after the drag and a tab
                // scrolled offscreen would never be revealed. Forget the
                // state so the first post-drag prepaint re-reveals it.
                last_focus.read(app).replace(None);
                return;
            }
            let viewport = scroll.bounds();
            let focused_tab = focused_project.and_then(|(index, close_focused)| {
                Some((scroll.bounds_for_item(index)?, close_focused))
            });
            let state = (focused_project, focused_tab, viewport);
            if last_focus.read(app).replace(Some(state)) == Some(state) {
                return;
            }

            // Reveal focus after a focus or layout change. Scrolling alone can move it offscreen.
            if let Some((tab, close_focused)) = focused_tab {
                let offset = scroll.offset();
                let x = focused_reveal_offset_x(
                    viewport.left(),
                    viewport.size.width,
                    tab.left(),
                    tab.size.width,
                    close_focused,
                    offset.x,
                );
                if x != offset.x {
                    scroll.set_offset(point(x, offset.y));
                    window.defer(app, |window, _| window.refresh());
                }
            }
        })
        .id("project-tab-list")
        .role(Role::TabList)
        .aria_label("Open projects")
        .flex()
        .flex_initial()
        .min_w(px(0.))
        .h_full()
        .gap(TAB_GAP)
        .overflow_x_scroll()
        .track_scroll(&tabs.scroll)
        // Restricting to the gesture axis stops GPUI remapping vertical
        // input to x natively; the handler below applies that mapping
        // itself, exactly once. Horizontal (trackpad) deltas are left to
        // GPUI's native x scrolling and its clamping.
        .restrict_scroll_to_axis()
        .on_scroll(cx.listener(|tabs, event: &ScrollEvent, window, cx| {
            let delta = event.delta.pixel_delta(window.line_height());
            if delta.x != px(0.) || delta.y == px(0.) {
                return;
            }
            let offset = tabs.scroll.offset();
            let x = (offset.x + delta.y).clamp(-tabs.scroll.max_offset().x, px(0.));
            if x != offset.x {
                tabs.scroll.set_offset(point(x, offset.y));
                cx.notify();
            }
            window.prevent_default();
            cx.stop_propagation();
        }))
        .on_key_down(cx.listener(|tabs, event: &KeyDownEvent, window, cx| {
            let modifiers = &event.keystroke.modifiers;
            if modifiers.control || modifiers.alt || modifiers.platform {
                return;
            }
            let forward = match event.keystroke.key.as_str() {
                "right" => true,
                "left" => false,
                _ => return,
            };
            if tabs.can_switch() {
                window.prevent_default();
                cx.stop_propagation();
                // A keyboard takeover ends any mouse drag, like the other
                // keyboard tab operations, instead of leaving a dormant
                // press that later moves would resurrect.
                tabs.cancel_tab_drag(window, cx);
                tabs.cycle_project_tab(forward, window, cx);
            }
        }))
        .children(tabs.projects.iter().enumerate().map(|(index, tab)| {
            let selected = tabs.active.as_deref() == Some(tab.id.as_str());
            let is_roving_stop = roving_tab_id.as_deref() == Some(tab.id.as_str());
            let open_id = tab.id.clone();
            let press_id = tab.id.clone();
            let close_id = tab.id.clone();
            let middle_close_id = tab.id.clone();
            let context_rename_id = tab.id.clone();
            let context_tabs = cx.weak_entity();
            let key_rename_id = tab.id.clone();
            let name = tab.name.clone();
            let close_label = format!("Close {name}");

            let shift = tab_shift(tab, drag.as_ref(), index, now, animate, window);
            let lifted = drag.as_ref().is_some_and(|drag| drag.lifted == index);
            let content = tab_frame()
                .relative()
                .left(shift)
                .when(lifted, |tab| tab.opacity(0.))
                .when(selected, |tab| {
                    tab.bg(rgb(palette.selection))
                        .border_color(rgb(palette.accent))
                })
                // Capture the middle button so closing neither activates
                // the tab nor moves focus onto the tab being closed.
                .capture_any_mouse_down(cx.listener(
                    move |tabs, event: &MouseDownEvent, window, cx| {
                        if enabled && event.button == MouseButton::Middle {
                            cx.stop_propagation();
                            window.prevent_default();
                            tabs.close_project(&middle_close_id, window, cx);
                        }
                    },
                ))
                .child(
                    tab_control(
                        format!("project-tab-{}", tab.id),
                        tab.focus.clone().tab_stop(is_roving_stop),
                        enabled,
                        palette,
                        cx,
                        move |tabs, window, cx, event| match event {
                            Some(ClickEvent::Mouse(_)) => {}
                            Some(ClickEvent::Touch(_)) => {
                                tabs.activate_from_pointer(Some(open_id.clone()), window, cx)
                            }
                            _ => tabs.activate(Some(open_id.clone()), window, cx),
                        },
                    )
                    .when(enabled, |control| {
                        control
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |tabs, event: &MouseDownEvent, window, cx| {
                                    if event.click_count == 2 {
                                        window.prevent_default();
                                        tabs.rename_open_project(press_id.clone(), window, cx);
                                    } else {
                                        tabs.press_project_tab(&press_id, event, window, cx);
                                    }
                                }),
                            )
                            .on_key_down(cx.listener(
                                move |tabs, event: &KeyDownEvent, window, cx| {
                                    let modifiers = &event.keystroke.modifiers;
                                    if event.keystroke.key == "f2"
                                        && !modifiers.control
                                        && !modifiers.alt
                                        && !modifiers.platform
                                    {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                        tabs.rename_open_project(key_rename_id.clone(), window, cx);
                                    }
                                },
                            ))
                    })
                    .role(Role::Tab)
                    .aria_label(name.clone())
                    .aria_selected(selected)
                    .min_w(px(40.))
                    .px(px(7.))
                    .text_color(rgb(if selected {
                        palette.text
                    } else {
                        palette.sidebar_muted
                    }))
                    .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
                    .child(div().truncate().child(tab.name.clone()))
                    .context_menu(move |menu, _, _| {
                        let tabs = context_tabs.clone();
                        let rename_id = context_rename_id.clone();
                        menu.item(
                            PopupMenuItem::new("Rename")
                                .icon(Icon::empty().path("refract/pencil.svg"))
                                .disabled(!enabled)
                                .on_click(move |_, window, app| {
                                    let _ = tabs.update(app, |tabs, cx| {
                                        tabs.rename_open_project(rename_id.clone(), window, cx);
                                    });
                                }),
                        )
                    }),
                )
                .child(
                    tab_control(
                        format!("project-tab-close-{}", tab.id),
                        tab.close_focus.clone().tab_stop(selected),
                        enabled,
                        palette,
                        cx,
                        move |tabs, window, cx, _pointer| tabs.close_project(&close_id, window, cx),
                    )
                    .role(Role::Button)
                    .aria_label(close_label.clone())
                    .flex_none()
                    .w(px(26.))
                    .tooltip(move |window, cx| Tooltip::new(close_label.clone()).build(window, cx))
                    .child(
                        svg()
                            .path("refract/close.svg")
                            .size(px(14.))
                            .text_color(rgb(palette.sidebar_muted)),
                    ),
                );
            // Keep the measured slot in place while the visible tab slides.
            div().flex_none().self_end().max_w(px(224.)).child(content)
        }));
    // Preview and marker follow the viewport but never extend the scrollable
    // contents, including when a tab is wider than the visible strip.
    let projects = div()
        .relative()
        .flex_initial()
        .min_w(px(0.))
        .h_full()
        .overflow_hidden()
        .child(projects)
        // Keep the track clear of the Windows resize border and the thumb above the selection underline.
        .child(
            crate::desktop_scrollbar(&tabs.scroll, palette)
                .axis(ScrollbarAxis::Horizontal)
                .styles(|styles| {
                    styles.track(|track| track.width(px(6.))).thumb(|thumb| {
                        thumb
                            .bg(rgb(palette.sidebar_muted))
                            .width(px(3.))
                            .inset(px(2.))
                    })
                }),
        )
        .when_some(drag, |viewport, drag| {
            viewport
                .child(drag.preview(tabs, palette))
                .children(drag.slot(&tabs.scroll, palette))
        });

    let strip = div()
        .id("project-tab-strip")
        .debug_selector(|| "project-tab-strip".into())
        .flex()
        .flex_none()
        .items_center()
        .w_full()
        .h(px(PROJECT_TAB_STRIP_HEIGHT))
        .px(px(8.))
        .gap(px(6.))
        .border_b_1()
        .border_color(rgb(palette.border))
        .bg(rgb(palette.sidebar))
        .text_color(rgb(palette.text))
        .text_size(px(12.))
        .on_action(cx.listener(|tabs, _: &OpenFind, window, cx| {
            tabs.active_view()
                .update(cx, |view, cx| view.open_find(window, cx));
        }))
        .on_action(cx.listener(|tabs, _: &FindNext, window, cx| {
            tabs.active_view()
                .update(cx, |view, cx| view.navigate_find(false, window, cx));
        }))
        .on_action(cx.listener(|tabs, _: &FindPrevious, window, cx| {
            tabs.active_view()
                .update(cx, |view, cx| view.navigate_find(true, window, cx));
        }))
        .child(
            tab_control(
                "project-tabs-home",
                tabs.home_focus.clone(),
                enabled,
                palette,
                cx,
                |tabs, window, cx, event| {
                    if matches!(event, Some(ClickEvent::Mouse(_) | ClickEvent::Touch(_))) {
                        tabs.activate_from_pointer(None, window, cx)
                    } else {
                        tabs.activate(None, window, cx)
                    }
                },
            )
            .role(Role::Button)
            .aria_label("Home")
            .aria_toggled(home_selected.into())
            .flex_none()
            .gap(px(6.))
            .px(px(8.))
            .font_weight(FontWeight::MEDIUM)
            .border_color(rgb(palette.input_border))
            .when(home_selected, |home| home.bg(rgb(palette.surface)))
            .child(
                svg()
                    .path("refract/home.svg")
                    .size(px(14.))
                    .text_color(rgb(palette.text)),
            )
            .when(width >= 560., |button| button.child("Home")),
        )
        .child(
            div()
                .flex_none()
                .w(px(1.))
                .h(px(22.))
                .bg(rgb(palette.border)),
        )
        // With no open projects the empty list is omitted entirely, so
        // the strip gap stays balanced around the divider.
        .when(!tabs.projects.is_empty(), |strip| strip.child(projects))
        .child(
            tab_control(
                "project-tabs-open",
                tabs.add_focus.clone(),
                tabs.can_create_project_tab(cx),
                palette,
                cx,
                |tabs, window, cx, _pointer| tabs.create_project_tab(window, cx),
            )
            .role(Role::Button)
            .aria_label("New project tab")
            .flex_none()
            .w(px(28.))
            .tooltip(|window, cx| Tooltip::new("New project tab").build(window, cx))
            .child(
                svg()
                    .path("refract/plus.svg")
                    .size(px(16.))
                    .text_color(rgb(palette.text)),
            ),
        )
        .child(
            tab_control(
                "project-tabs-search",
                tabs.search_focus.clone(),
                enabled,
                palette,
                cx,
                |tabs, window, cx, _pointer| tabs.toggle_project_search(window, cx),
            )
            .role(Role::Button)
            .aria_label("Search projects")
            .when(tabs.tab_search.is_some(), |button| {
                button
                    .bg(rgb(palette.selection))
                    .border_color(rgb(palette.input_border))
            })
            .flex_none()
            .w(px(28.))
            .tooltip(|window, cx| Tooltip::new("Search projects").build(window, cx))
            .child(
                svg()
                    .path("refract/search.svg")
                    .size(px(14.))
                    .text_color(rgb(if tabs.tab_search.is_some() {
                        palette.text
                    } else {
                        palette.sidebar_muted
                    })),
            ),
        )
        .child(drag_events(cx));

    let spacer = div()
        .flex_1()
        .min_w(px(if width < 480. { 12. } else { 28. }))
        .h_full()
        .flex();
    #[cfg(windows)]
    let (strip, spacer) = {
        use crate::window_chrome;
        (
            strip.pr(px(8.) + window_chrome::controls_width(window)),
            spacer.when(!window.is_fullscreen(), |space| {
                space.child(window_chrome::drag_space(
                    px(PROJECT_TAB_STRIP_HEIGHT - 1.),
                    window_chrome::resize_strip(window),
                ))
            }),
        )
    };
    strip.child(spacer).when(!home_selected, |strip| {
        let view = tabs.active_view().clone();
        // Leave a scrollable tab and a drag target even on very narrow windows.
        if width < 480. {
            use gpui_component::{
                Disableable, Sizable,
                button::{Button, ButtonVariants},
                popover::Popover,
            };
            return strip.child(
                Popover::new("workspace-overflow")
                    .anchor(gpui::Anchor::TopRight)
                    .trigger(
                        Button::new("workspace-overflow-toggle")
                            .debug_selector(|| "workspace-overflow-toggle".into())
                            .ghost()
                            .small()
                            .disabled(!enabled)
                            .icon(Icon::empty().path("refract/ellipsis.svg"))
                            .accessibility_label("Workspace controls")
                            .tooltip("Workspace controls"),
                    )
                    .content(move |_, _, cx| {
                        view.update(cx, |view, cx| view.workspace_actions(width, palette, cx))
                    }),
            );
        }
        let actions = view
            .update(cx, |view, cx| view.workspace_actions(width, palette, cx))
            .when(!enabled, |actions| {
                actions
                    .relative()
                    .opacity(0.55)
                    .child(div().absolute().inset_0().occlude())
            });
        if animate {
            strip.child(
                actions.with_animation(
                    "workspace-actions",
                    Animation::new(crate::workspace_motion::LAYOUT_DURATION)
                        .with_easing(crate::workspace_motion::layout_ease),
                    |actions, progress| actions.opacity(progress),
                ),
            )
        } else {
            strip.child(actions)
        }
    })
}

/// The scroll offset that reveals a focused tab in the strip.
///
/// The tab is revealed by the edge holding focus: its left edge for the
/// label, or the edge that puts its close button in view when the close
/// button is focused. A tab wider than the viewport aligns that edge
/// with the viewport instead of scrolling past it.
fn focused_reveal_offset_x(
    viewport_left: gpui::Pixels,
    viewport_width: gpui::Pixels,
    tab_left: gpui::Pixels,
    tab_width: gpui::Pixels,
    close_focused: bool,
    offset_x: gpui::Pixels,
) -> gpui::Pixels {
    let visible_width = tab_width.min(viewport_width);
    let left = if close_focused {
        tab_left + tab_width - visible_width
    } else {
        tab_left
    };
    let min_offset = viewport_left - left;
    let max_offset = min_offset + (viewport_width - visible_width);
    offset_x.clamp(min_offset, max_offset)
}

fn tab_frame() -> Div {
    div()
        .flex()
        .items_center()
        .h(px(36.))
        .max_w(px(224.))
        .px(px(3.))
        .gap(TAB_GAP)
        .rounded_t(px(6.))
        .border_b_2()
        .border_color(transparent_black())
}

fn tab_control(
    id: impl Into<SharedString>,
    focus: FocusHandle,
    enabled: bool,
    palette: Palette,
    cx: &Context<ProjectTabs>,
    activate: impl Fn(&mut ProjectTabs, &mut Window, &mut Context<ProjectTabs>, Option<&ClickEvent>)
    + Clone
    + 'static,
) -> Stateful<Div> {
    let id = id.into();
    div()
        .id(id.clone())
        .accessibility_id(id.clone())
        .debug_selector(move || id.to_string())
        .h(px(28.))
        .flex()
        .track_focus(&focus)
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(transparent_black())
        .when(!enabled, |control| control.opacity(0.55))
        .when(enabled, |control| {
            let click = activate.clone();
            let accessible_tabs = cx.entity().downgrade();
            control
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(palette.hover)).text_color(rgb(palette.text)))
                .active(move |style| style.bg(rgb(palette.selection)))
                // A solid shadow shows through the transparent tab title on keyboard activation.
                .focus_visible(move |style| style.border_color(rgb(palette.focus)))
                // GPUI turns Enter and Space on a focused control into
                // keyboard clicks; report those (and accessibility
                // activation) as non-pointer so callers can keep mouse
                // and keyboard activation distinct, while close and
                // create treat both the same.
                .on_click(cx.listener(move |tabs, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    click(tabs, window, cx, Some(event));
                }))
                .on_a11y_action(AccessibleAction::Click, move |_, window, app| {
                    let _ =
                        accessible_tabs.update(app, |tabs, cx| activate(tabs, window, cx, None));
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The viewport below spans x=100..300.

    #[test]
    fn reveal_keeps_a_visible_tab_at_the_current_offset() {
        // Painted at 200..280 under offset -50, inside the viewport,
        // whichever edge holds focus.
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(250.), px(80.), false, px(-50.)),
            px(-50.)
        );
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(250.), px(80.), true, px(-50.)),
            px(-50.)
        );
    }

    #[test]
    fn reveal_scrolls_just_enough_for_an_offscreen_right_tab() {
        // Unscrolled 400..480: align its right edge with the viewport's.
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(400.), px(80.), false, px(0.)),
            px(-180.)
        );
    }

    #[test]
    fn reveal_scrolls_back_for_an_offscreen_left_tab() {
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(100.), px(80.), false, px(-500.)),
            px(0.)
        );
    }

    #[test]
    fn reveal_aligns_the_focused_edge_of_a_tab_wider_than_the_viewport() {
        // Label focus aligns the left edge with the viewport's left.
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(300.), px(350.), false, px(0.)),
            px(-200.)
        );
        // Close-button focus aligns the right edge with the viewport's right.
        assert_eq!(
            focused_reveal_offset_x(px(100.), px(200.), px(300.), px(350.), true, px(0.)),
            px(-350.)
        );
    }
}
