use super::{Library, Palette, Selection};
use gpui::{BoxShadow, Context, Window, div, point, prelude::*, px, rgb, svg};
use gpui_component::tooltip::Tooltip;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
enum FadePhase {
    #[default]
    Settled,
    WaitingForContent,
    Running(Instant),
}

#[derive(Default)]
pub(super) struct ToolBodyFade(Cell<FadePhase>);

impl ToolBodyFade {
    const DURATION: Duration = Duration::from_millis(200);

    fn opacity(&self, now: Instant, ready: bool, skip: bool) -> Option<f32> {
        if !ready {
            return None;
        }
        if skip {
            self.0.set(FadePhase::Settled);
            return None;
        }
        let start = match self.0.get() {
            FadePhase::Settled => return None,
            FadePhase::WaitingForContent => {
                self.0.set(FadePhase::Running(now));
                now
            }
            FadePhase::Running(start) => start,
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Self::DURATION {
            self.0.set(FadePhase::Settled);
            return None;
        }
        let progress = elapsed.as_secs_f32() / Self::DURATION.as_secs_f32();
        let ease = gpui::base::animation::cubic_bezier(0.2, 0.7, 0.2, 1.0);
        Some(0.82 + 0.18 * ease(progress))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceTool {
    ProjectInfo,
    Versions,
    Comments,
    Logs,
}

impl WorkspaceTool {
    fn label(self) -> &'static str {
        match self {
            Self::ProjectInfo => "Project Info",
            Self::Versions => "Versions",
            Self::Comments => "Comments",
            Self::Logs => "Logs",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::ProjectInfo => "tool-info",
            Self::Versions => "tool-versions",
            Self::Comments => "tool-comments",
            Self::Logs => "tool-logs",
        }
    }
}

impl Selection {
    pub(super) fn expanded_tools(&self) -> bool {
        self.tools_expanded.unwrap_or_else(|| {
            !self.comparisons.is_empty()
                || self.tool == Some(WorkspaceTool::Logs)
                    && self.build_logs.as_ref().is_some_and(|view| view.expanded)
        })
    }
}

impl Library {
    pub(super) fn select_workspace_tool(
        &mut self,
        tool: WorkspaceTool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.tool == Some(tool) {
            return;
        }
        selection.tool_body_fade.0.set(if selection.tool.is_some() {
            FadePhase::WaitingForContent
        } else {
            FadePhase::Settled
        });
        selection.tool = Some(tool);
        self.last_tool = tool;
        if selection.tools_expanded != Some(true) {
            selection.tools_expanded = None;
        }
        if tool != WorkspaceTool::Versions {
            selection.comparisons.clear();
        }
        match tool {
            WorkspaceTool::ProjectInfo => self.load_project_info(window, cx),
            WorkspaceTool::Comments => self.load_workspace_comments(window, cx),
            WorkspaceTool::Logs => self.load_build_logs(window, cx),
            WorkspaceTool::Versions => {}
        }
        cx.notify();
    }

    pub(super) fn close_workspace_tools(&mut self, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection
            && selection.tool.take().is_some()
        {
            selection.comparisons.clear();
            selection.tools_expanded = None;
            cx.notify();
        }
    }

    fn toggle_workspace_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.tool.is_some())
        {
            self.close_workspace_tools(cx);
        } else {
            self.select_workspace_tool(self.last_tool, window, cx);
        }
    }

    pub(super) fn workspace_tools_button(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        tool_button(
            "project-tools",
            "",
            selection.tool.is_some(),
            palette,
            cx,
            Self::toggle_workspace_tools,
        )
        .aria_label("Tools")
        .aria_expanded(selection.tool.is_some())
        .child(
            svg()
                .path("refract/wrench.svg")
                .size(px(18.))
                .text_color(rgb(palette.muted)),
        )
        .w(px(26.))
        .h(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(rgb(palette.input_border))
        .tooltip(|window, cx| Tooltip::new("Tools").build(window, cx))
    }

    pub(super) fn workspace_tools_pane(
        &self,
        selection: &Selection,
        tool: WorkspaceTool,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let expanded = selection.expanded_tools();
        let tabs = [
            WorkspaceTool::ProjectInfo,
            WorkspaceTool::Versions,
            WorkspaceTool::Comments,
            WorkspaceTool::Logs,
        ];
        let body = match tool {
            WorkspaceTool::ProjectInfo => self
                .project_info_pane(selection, palette, cx)
                .into_any_element(),
            WorkspaceTool::Versions => self
                .versions_pane(selection, palette, cx)
                .into_any_element(),
            WorkspaceTool::Comments => self
                .comments_pane(selection, palette, cx)
                .into_any_element(),
            WorkspaceTool::Logs => self
                .build_output_pane(selection, palette, cx)
                .into_any_element(),
        };
        let ready = match tool {
            WorkspaceTool::ProjectInfo | WorkspaceTool::Logs => true,
            WorkspaceTool::Versions => selection.versions.is_some(),
            WorkspaceTool::Comments => selection.comments.is_some(),
        };
        let focus = &selection.tool_body_focus;
        let skip = cx.reduce_motion()
            || !window.is_visible()
            || (window.last_input_was_keyboard() && focus.contains_focused(window, cx));
        let opacity = selection
            .tool_body_fade
            .opacity(cx.background_executor().now(), ready, skip);
        if opacity.is_some() {
            window.request_animation_frame();
        }
        div()
            .id("tools-panel")
            .flex_1()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.canvas))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(2.))
                    .p_2()
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .children(tabs.into_iter().map(|tab| {
                        let active = tab == tool;
                        tool_button(
                            tab.id(),
                            tab.label(),
                            active,
                            palette,
                            cx,
                            move |library, window, cx| {
                                library.select_workspace_tool(tab, window, cx)
                            },
                        )
                        .aria_toggled(active.into())
                        .px(px(10.))
                        .py(px(8.))
                        .text_size(px(12.))
                        .text_color(rgb(if active {
                            palette.text
                        } else {
                            palette.muted
                        }))
                    }))
                    .child(
                        tool_button(
                            "expand-tools",
                            if expanded {
                                "Collapse panel"
                            } else {
                                "Expand panel"
                            },
                            expanded,
                            palette,
                            cx,
                            |library, _, cx| {
                                if let Some(selection) = &mut library.selection {
                                    selection.tools_expanded = Some(!selection.expanded_tools());
                                    cx.notify();
                                }
                            },
                        )
                        .ml_auto()
                        .px(px(10.))
                        .py(px(8.))
                        .text_size(px(11.))
                        .text_color(rgb(palette.muted)),
                    ),
            )
            .child(
                div()
                    .id("tool-body")
                    .track_focus(focus)
                    .flex_1()
                    .min_h(px(0.))
                    .when_some(opacity, |body, opacity| body.opacity(opacity))
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_body_fades_once_when_ready_and_settles_when_interrupted() {
        let fade = ToolBodyFade(Cell::new(FadePhase::WaitingForContent));
        let now = Instant::now();
        let content_ready = now + Duration::from_secs(1);
        assert_eq!(fade.opacity(now, false, false), None);
        assert_eq!(fade.opacity(content_ready, true, false), Some(0.82));
        let midpoint = content_ready + ToolBodyFade::DURATION / 2;
        let opacity = fade.opacity(midpoint, true, false).unwrap();
        assert!(opacity > 0.82 && opacity < 1.0);
        assert_eq!(fade.opacity(midpoint, true, true), None);
        assert_eq!(fade.opacity(midpoint, true, false), None);

        fade.0.set(FadePhase::WaitingForContent);
        assert_eq!(fade.opacity(now, true, false), Some(0.82));
        let finished = now + ToolBodyFade::DURATION;
        assert_eq!(fade.opacity(finished, true, false), None);
        assert_eq!(
            fade.opacity(finished + Duration::from_secs(1), true, false),
            None
        );
    }
}

pub(super) fn tool_button<F>(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    selected: bool,
    palette: Palette,
    cx: &Context<Library>,
    activate: F,
) -> gpui::Stateful<gpui::Div>
where
    F: Fn(&mut Library, &mut Window, &mut Context<Library>) + Clone + 'static,
{
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .when(!label.is_empty(), |button| {
            button.aria_label(label.clone()).child(label)
        })
        .debug_selector(|| id.to_owned())
        .tab_index(3)
        .rounded_md()
        .px_1()
        .py_1()
        .cursor_pointer()
        .when(selected, |button| button.bg(rgb(palette.selection)))
        .hover(move |style| style.bg(rgb(palette.selection)))
        .focus_visible(move |style| {
            style.shadow(vec![BoxShadow {
                color: rgb(palette.accent).into(),
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(2.),
                inset: false,
            }])
        })
        .on_click(cx.listener(move |library, _, window, cx| activate(library, window, cx)))
}
