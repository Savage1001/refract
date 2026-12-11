use crate::{
    Palette,
    editor_find_view::{FindNext, FindPrevious, OpenFind},
    project_tabs::ProjectTabs,
};
use gpui::{
    AccessibleAction, BoxShadow, Context, Div, FocusHandle, FontWeight, IntoElement, Role,
    SharedString, Stateful, Window, div, point, prelude::*, px, rgb, svg, transparent_black,
};
use gpui_component::tooltip::Tooltip;
use std::cell::Cell;

pub(super) const PROJECT_TAB_STRIP_HEIGHT: f32 =
    refract_native::workspace_layout::WORKSPACE_HEADER_HEIGHT;

pub(super) fn project_tab_strip(
    tabs: &ProjectTabs,
    window: &Window,
    palette: Palette,
    cx: &Context<ProjectTabs>,
) -> impl IntoElement {
    let enabled = tabs.can_switch();
    let home_selected = tabs.active.is_none();
    let focused_project = tabs.projects.iter().enumerate().find_map(|(index, tab)| {
        let close_focused = tab.close_focus.is_focused(window);
        (close_focused || tab.focus.is_focused(window)).then_some((index, close_focused))
    });
    let scroll = tabs.scroll.clone();
    let projects = div()
        .on_children_prepainted(move |_, window, app| {
            let viewport = scroll.bounds();
            let focused_tab = focused_project.and_then(|(index, close_focused)| {
                Some((scroll.bounds_for_item(index)?, close_focused))
            });
            let state = (focused_project, focused_tab, viewport);
            let last_focus =
                window.use_keyed_state("project-tab-list-focus", app, |_, _| Cell::new(None));
            if last_focus.read(app).replace(Some(state)) == Some(state) {
                return;
            }

            // Reveal focus after a focus or layout change. Scrolling alone can move it offscreen.
            if let Some((tab, close_focused)) = focused_tab {
                let offset = scroll.offset();
                let visible_width = tab.size.width.min(viewport.size.width);
                let left = if close_focused {
                    tab.right() - visible_width
                } else {
                    tab.left()
                };
                let min_offset = viewport.left() - left;
                let max_offset = min_offset + (viewport.size.width - visible_width);
                let x = offset.x.clamp(min_offset, max_offset);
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
        .gap(px(2.))
        .overflow_x_scroll()
        .track_scroll(&tabs.scroll)
        .children(tabs.projects.iter().map(|tab| {
            let selected = tabs.active.as_deref() == Some(tab.id.as_str());
            let open_id = tab.id.clone();
            let close_id = tab.id.clone();
            let name = tab.name.clone();
            let close_label = format!("Close {name}");

            div()
                .flex()
                .flex_none()
                .items_center()
                .self_end()
                .h(px(36.))
                .max_w(px(224.))
                .px(px(3.))
                .gap(px(2.))
                .rounded_t(px(6.))
                .border_b_2()
                .border_color(transparent_black())
                .when(selected, |tab| {
                    tab.bg(rgb(palette.selection))
                        .border_color(rgb(palette.accent))
                })
                .child(
                    tab_control(
                        format!("project-tab-{}", tab.id),
                        &tab.focus,
                        enabled,
                        palette,
                        cx,
                        move |tabs, window, cx| tabs.activate(Some(open_id.clone()), window, cx),
                    )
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
                    .child(div().truncate().child(tab.name.clone())),
                )
                .child(
                    tab_control(
                        format!("project-tab-close-{}", tab.id),
                        &tab.close_focus,
                        enabled,
                        palette,
                        cx,
                        move |tabs, window, cx| tabs.close_project(&close_id, window, cx),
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
                )
        }));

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
                &tabs.home_focus,
                enabled,
                palette,
                cx,
                |tabs, window, cx| tabs.activate(None, window, cx),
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
            .child("Home"),
        )
        .child(
            div()
                .flex_none()
                .w(px(1.))
                .h(px(22.))
                .bg(rgb(palette.border)),
        )
        .child(projects)
        .child(
            tab_control(
                "project-tabs-open",
                &tabs.add_focus,
                tabs.can_create_project_tab(cx),
                palette,
                cx,
                |tabs, window, cx| tabs.create_project_tab(window, cx),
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
        );

    #[cfg(windows)]
    let strip = strip.when(!window.is_fullscreen(), |strip| {
        use crate::window_chrome;

        strip.pr(window_chrome::controls_width(window)).child(
            div()
                .flex_1()
                .min_w(px(28.))
                .h_full()
                .flex()
                .child(window_chrome::drag_space(
                    px(PROJECT_TAB_STRIP_HEIGHT - 1.),
                    window_chrome::resize_strip(window),
                )),
        )
    });

    strip
}

fn tab_control(
    id: impl Into<SharedString>,
    focus: &FocusHandle,
    enabled: bool,
    palette: Palette,
    cx: &Context<ProjectTabs>,
    activate: impl Fn(&mut ProjectTabs, &mut Window, &mut Context<ProjectTabs>) + Clone + 'static,
) -> Stateful<Div> {
    let id = id.into();
    div()
        .id(id.clone())
        .accessibility_id(id.clone())
        .debug_selector(move || id.to_string())
        .h(px(28.))
        .flex()
        .track_focus(focus)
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
                .focus_visible(move |style| {
                    style
                        .border_color(rgb(palette.focus))
                        .shadow(vec![BoxShadow {
                            color: rgb(palette.focus).into(),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(0.),
                            spread_radius: px(1.),
                            inset: false,
                        }])
                })
                // GPUI turns Enter and Space on a focused control into clicks.
                .on_click(cx.listener(move |tabs, _, window, cx| {
                    cx.stop_propagation();
                    click(tabs, window, cx);
                }))
                .on_a11y_action(AccessibleAction::Click, move |_, window, app| {
                    let _ = accessible_tabs.update(app, |tabs, cx| activate(tabs, window, cx));
                })
        })
}
