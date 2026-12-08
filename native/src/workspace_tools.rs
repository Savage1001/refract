use super::{Library, Palette, Selection};
use gpui::{BoxShadow, Context, Window, div, point, prelude::*, px, rgb, svg};
use gpui_component::tooltip::Tooltip;
use refract_native::workspace_layout::WorkspaceLayout;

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

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ToolsExpansion {
    Manual,
    Comparison,
    Logs,
}

impl Selection {
    pub(super) fn expanded_tools(&self) -> bool {
        self.tools_expansion.is_some()
    }

    pub(super) fn update_tools_expansion(
        &mut self,
        reason: ToolsExpansion,
        open: bool,
        window: &Window,
    ) {
        if open {
            if self.tools_expansion.is_none()
                && !WorkspaceLayout::compact(window.viewport_size().width.into())
            {
                self.tools_expansion = Some(reason);
            }
        } else if self.tools_expansion == Some(reason) {
            self.tools_expansion = None;
        }
    }

    pub(super) fn clear_comparisons(&mut self) {
        self.comparisons.clear();
        if self.tools_expansion == Some(ToolsExpansion::Comparison) {
            self.tools_expansion = None;
        }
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
        if selection.tool.is_some() {
            selection.workspace_motion.request_tools_entry();
        } else {
            selection.workspace_motion.request_layout(None);
        }
        selection.tool = Some(tool);
        self.last_tool = tool;
        if selection.tools_expansion != Some(ToolsExpansion::Manual) {
            selection.tools_expansion = None;
        }
        if tool != WorkspaceTool::Versions {
            selection.clear_comparisons();
        }
        match tool {
            WorkspaceTool::ProjectInfo => self.load_project_info(window, cx),
            WorkspaceTool::Comments => self.load_workspace_comments(window, cx),
            WorkspaceTool::Logs => self.load_build_logs(window, cx),
            WorkspaceTool::Versions => {}
        }
        self.sync_pdf_visibility(window, cx);
        cx.notify();
    }

    pub(super) fn close_workspace_tools(&mut self, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection
            && selection.tool.take().is_some()
        {
            selection.workspace_motion.clear_tools_entry();
            selection.clear_comparisons();
            selection.tools_expansion = None;
            cx.notify();
        }
    }

    fn toggle_workspace_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection
            && selection.tool.is_some()
        {
            selection.workspace_motion.request_layout(None);
            self.close_workspace_tools(cx);
            self.sync_pdf_visibility(window, cx);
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
        palette: Palette,
        opacity: Option<f32>,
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
                            false,
                            palette,
                            cx,
                            |library, _, cx| {
                                if let Some(selection) = &mut library.selection {
                                    selection.tools_expansion = (!selection.expanded_tools())
                                        .then_some(ToolsExpansion::Manual);
                                    cx.notify();
                                }
                            },
                        )
                        .aria_expanded(expanded)
                        .aria_label(if expanded {
                            "Collapse tools panel"
                        } else {
                            "Expand tools panel"
                        })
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
                    .track_focus(&selection.workspace_motion.tools_focus)
                    .flex_1()
                    .min_h(px(0.))
                    .when_some(opacity, |body, opacity| body.opacity(opacity))
                    .child(body),
            )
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
            button
                .px(px(8.))
                .py(px(6.))
                .aria_label(label.clone())
                .child(label)
        })
        .debug_selector(|| id.to_owned())
        .tab_index(3)
        .rounded_md()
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
