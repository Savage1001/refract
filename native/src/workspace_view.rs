use super::*;

impl Library {
    pub(super) fn workspace_viewport_height(&self, window: &Window) -> Pixels {
        let tab_strip_height = if self.tab.is_some() {
            px(crate::project_tab_strip::PROJECT_TAB_STRIP_HEIGHT)
        } else {
            px(0.)
        };
        (window.viewport_size().height - tab_strip_height).max(px(0.))
    }

    pub(super) fn workspace(
        &self,
        selection: &Selection,
        window: &Window,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width = f32::from(window.viewport_size().width);
        #[cfg(windows)]
        let window_chrome_here = self.tab.is_none() && !window.is_fullscreen();
        let collapsed = self.workspace_layout.sidebar_collapsed;
        let sidebar = self.workspace_layout.sidebar_width(width);
        let slide = selection.sidebar_slide.get().and_then(|slide| {
            if window.last_input_was_keyboard()
                && (self.sidebar_body_focus.contains_focused(window, cx)
                    || self.home_focus.is_focused(window)
                    || self.sidebar_resize_focus.is_focused(window))
            {
                None
            } else {
                slide.frame(width, sidebar, window, cx)
            }
        });
        if slide.is_none() {
            selection.sidebar_slide.set(None);
        }
        let sidebar_edge = slide.unwrap_or(sidebar);
        let sidebar_openness = ((sidebar_edge - 56.)
            / (self.workspace_layout.expanded_sidebar_width(width) - 56.))
            .clamp(0., 1.);
        let sidebar_opacity = if collapsed {
            selection.sidebar_fade.stop();
            None
        } else {
            selection.sidebar_fade.frame(window, cx)
        };
        let sidebar_geometry = SidebarGeometry::new(window, sidebar);
        let sidebar_disclosure = if collapsed || selection.conversation.read(cx).sidebar_open {
            selection.sidebar_disclosure.settle();
            None
        } else {
            selection.sidebar_disclosure.frame(
                sidebar_geometry,
                self.outline.read(cx).has_measurement(),
                &self.sidebar_body_focus,
                window,
                cx,
            )
        };
        let editor_width = slide.map_or_else(
            || self.workspace_layout.editor_width(width),
            |edge| self.workspace_layout.editor_width_at_sidebar(width, edge),
        );
        let visible = self.displayed_panes(selection, width);
        let left = visible.editor || visible.agent;
        let split = left && (visible.preview || selection.tool.is_some());
        let content_width = (width - sidebar_edge).max(0.);
        let content_height =
            (f32::from(self.workspace_viewport_height(window)) - WORKSPACE_HEADER_HEIGHT).max(0.);
        let margin = if width <= 800. { 10. } else { 16. };
        let agent_height = if !visible.agent {
            0.
        } else if visible.editor {
            (self.docked_agent_height(selection.conversation.read(cx), window, cx) + margin)
                .min(content_height)
        } else {
            content_height
        };
        let target = PaneSizes {
            left: if split {
                editor_width
            } else if left {
                content_width
            } else {
                0.
            },
            editor: if visible.editor {
                content_height - agent_height
            } else {
                0.
            },
            agent: agent_height,
            agent_top: if visible.agent && !visible.editor {
                margin
            } else {
                0.
            },
        };
        let pane_slide = selection.workspace_motion.pane_frame(
            visible,
            target,
            selection.tool.is_none(),
            window,
            cx,
        );
        let sizes = pane_slide.unwrap_or(target);
        let preview_width = (content_width - sizes.left).max(0.);
        let opacity = selection
            .workspace_motion
            .frame(selection, visible, window, cx);
        let shell = div()
            .id("workspace-shell")
            .track_focus(&selection.workspace_motion.shell_focus)
            .flex()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .when_some(opacity.for_surface(Surface::Shell), |shell, opacity| {
                shell.opacity(opacity)
            })
            .when(left || sizes.left > 0., |shell| {
                shell.child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .when(pane_slide.is_some(), |pane| {
                            pane.w(px(sizes.left)).flex_none().overflow_hidden()
                        })
                        .when(pane_slide.is_none() && split, |pane| {
                            pane.w(px(editor_width)).flex_none()
                        })
                        .when(pane_slide.is_none() && !split, |pane| pane.flex_1())
                        .when(visible.editor || sizes.editor > 0., |pane| {
                            let editor = self.source_pane(selection, width, palette, cx);
                            if pane_slide.is_some() {
                                pane.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_h(px(0.))
                                        .h(px(sizes.editor))
                                        .overflow_hidden()
                                        .child(editor),
                                )
                            } else {
                                pane.child(editor)
                            }
                        })
                        .when(visible.agent || sizes.agent > 0., |pane| {
                            // Hand the slide props to the conversation pane
                            // entity (the Library render owns the timeline)
                            // and render it as a cached child view: the
                            // backend reuses the subtree until the pane is
                            // notified, so streaming tokens re-render only
                            // the pane. A prop change (slide opacity in
                            // particular, which the cache key cannot see)
                            // busts the cache explicitly.
                            let conversation = &selection.conversation;
                            let props = conversation.read(cx);
                            let entry_busy = self.entry_write_task.is_some();
                            let idle_busy = self.busy(WriteLane::PROJECT_IDLE);
                            let changed = props.editor_shown.get() != visible.editor
                                || props.animated.get() != pane_slide.is_some()
                                || props.messages_opacity.get()
                                    != opacity.for_surface(Surface::ChatMessages)
                                || props.entry_write_busy.get() != entry_busy
                                || props.idle_busy.get() != idle_busy;
                            props.editor_shown.set(visible.editor);
                            props.animated.set(pane_slide.is_some());
                            props
                                .messages_opacity
                                .set(opacity.for_surface(Surface::ChatMessages));
                            props.entry_write_busy.set(entry_busy);
                            props.idle_busy.set(idle_busy);
                            if changed {
                                gpui::App::notify(cx, conversation.entity_id());
                            }
                            // The cached style must give the pane a definite
                            // size: fill the slide wrapper while animating,
                            // else the docked height (editor shown) or the
                            // remaining column height (chat only), matching
                            // the root div's own h/flex classes in its render.
                            let conversation_style = if pane_slide.is_some() {
                                StyleRefinement::default().size_full()
                            } else if visible.editor {
                                StyleRefinement::default()
                                    .w_full()
                                    .h(px((agent_height - margin).max(0.)))
                            } else {
                                StyleRefinement::default()
                                    .w_full()
                                    .h(px((content_height - 2. * margin).max(0.)))
                            };
                            if pane_slide.is_some() {
                                pane.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_h(px(0.))
                                        .h(px(sizes.agent))
                                        .pt(px(sizes.agent_top))
                                        .overflow_hidden()
                                        .child(conversation.clone().cached(conversation_style)),
                                )
                            } else {
                                pane.child(conversation.clone().cached(conversation_style))
                            }
                        }),
                )
            })
            .when(split && pane_slide.is_none(), |shell| {
                shell.child(self.workspace_divider(
                    Divider::Editor,
                    editor_width,
                    palette,
                    window,
                    cx,
                ))
            })
            .when_some(selection.tool, |shell, tool| {
                shell.child(self.workspace_tools_pane(
                    selection,
                    tool,
                    palette,
                    opacity.for_surface(Surface::Tools),
                    cx,
                ))
            })
            .when(
                visible.preview || (pane_slide.is_some() && preview_width > 0.),
                |shell| {
                    let preview = self.compile_pane(
                        selection,
                        preview_width,
                        window,
                        palette,
                        opacity.for_surface(Surface::PdfPages),
                        cx,
                    );
                    if pane_slide.is_some() {
                        shell.child(
                            div()
                                .flex()
                                .flex_none()
                                .w(px(preview_width))
                                .overflow_hidden()
                                .child(preview),
                        )
                    } else {
                        shell.child(preview)
                    }
                },
            );
        let home = div()
            .id("home")
            .debug_selector(|| "workspace-home".into())
            .role(gpui::Role::Button)
            .aria_label("Your Projects")
            .track_focus(&self.home_focus)
            .when(slide.is_some(), |home| {
                home.absolute()
                    .left(px(18.))
                    .opacity(((sidebar_edge - 134.) / (sidebar - 134.)).clamp(0., 1.))
            })
            .cursor_pointer()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .rounded_md()
            .ml(px(-8.))
            .px(px(8.))
            .py(px(6.))
            .text_size(px(15.))
            .font_weight(FontWeight(650.))
            .focus(move |style| style.bg(rgb(palette.selection)))
            .hover(move |style| style.bg(rgb(palette.selection)))
            .child(
                img(REFRACT_LOGO.clone())
                    .debug_selector(|| "workspace-home-logo".into())
                    .size(px(28.))
                    .rounded(px(7.)),
            )
            // Hide the label below 140 px of sidebar content width.
            .when(sidebar > 165., |home| {
                home.child(tracked_label::tracked_label("Refract", -0.02))
            })
            .on_click(cx.listener(|library, _, window, cx| library.show_projects(window, cx)))
            .on_key_down(
                cx.listener(|library, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                        library.show_projects(window, cx);
                    }
                }),
            );
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            // The branding row sits 11 px lower than the title bar. Paint the
            // sidebar behind both rows so the body can't cover its controls.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(sidebar_edge))
                    .bg(rgb(palette.sidebar)),
            )
            .child(
                div()
                    .flex()
                    .h(px(WORKSPACE_HEADER_HEIGHT))
                    .flex_none()
                    .items_center()
                    .bg(rgb(palette.sidebar))
                    .child(
                        div()
                            .w(px(sidebar_edge))
                            .flex_none()
                            .h_full()
                            .flex()
                            .items_center()
                            .relative()
                            .top(px(11.))
                            .px(px(14. + 4. * sidebar_openness))
                            .when(collapsed, |bar| bar.justify_center())
                            .when(!collapsed, |bar| bar.justify_between().child(home))
                            .when(slide.is_some(), |bar| bar.justify_end())
                            .map(|bar| {
                                #[cfg(windows)]
                                let bar = bar.when(!collapsed && window_chrome_here, |bar| {
                                    bar.child(window_chrome::drag_space(
                                        px(WORKSPACE_HEADER_HEIGHT - 11.),
                                        px(0.),
                                    ))
                                });
                                bar
                            })
                            .child(self.sidebar_collapse_button(sidebar_openness, palette, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .items_center()
                            .pl_3()
                            .overflow_hidden()
                            .border_b_1()
                            .border_color(rgb(palette.border))
                            .child(self.project_name_control(
                                &selection.project,
                                window,
                                palette,
                                cx,
                            ))
                            .map(|title| {
                                #[cfg(windows)]
                                let title = title.when(window_chrome_here, |title| {
                                    title.child(window_chrome::drag_space(
                                        px(WORKSPACE_HEADER_HEIGHT),
                                        window_chrome::resize_strip(window),
                                    ))
                                });
                                title
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .h_full()
                            .gap(px(6.))
                            .pr_3()
                            .map(|actions| {
                                #[cfg(windows)]
                                let actions = actions.when(window_chrome_here, |actions| {
                                    actions.pr(px(12.) + window_chrome::controls_width(window))
                                });
                                actions
                            })
                            .flex_none()
                            .border_b_1()
                            .border_color(rgb(palette.border))
                            .child(self.workspace_pane_buttons(
                                visible,
                                WorkspaceLayout::compact(width),
                                palette,
                                cx,
                            ))
                            .child(self.workspace_tools_button(selection, palette, cx))
                            .child(self.export_project_button(palette, cx)),
                    ),
            )
            .when(!visible.preview, |workspace| {
                workspace.children(selection.build.sync_error.clone().map(|error| {
                    div()
                        .px_3()
                        .py_1()
                        .text_color(rgb(palette.warning))
                        .child(error)
                }))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div()
                            .id("project-sidebar-body")
                            .debug_selector(|| "project-sidebar-body".into())
                            .track_focus(&self.sidebar_body_focus)
                            .w(px(sidebar_edge))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .border_r_1()
                            .border_color(rgb(palette.border))
                            .overflow_hidden()
                            .when(!collapsed, |panel| {
                                let palette = Palette {
                                    muted: palette.sidebar_muted,
                                    ..palette
                                };
                                panel.child(div()
                                    .w(px(sidebar - 1.))
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .px_3()
                                    .pb_3()
                                    .child(
                                        div()
                                            .flex_none()
                                            .pt(px(61.))
                                            .pb_2()
                                            .px(px(10.))
                                            .text_size(px(11.))
                                            .line_height(px(16.5))
                                            .font_weight(FontWeight(650.))
                                            .text_color(rgb(palette.muted))
                                            .child(tracked_label::tracked_label("PROJECT", 0.12)),
                                    )

                                    .child(self.project_sidebar_tabs(selection, palette, cx))
                                    .child(div()
                                        .id("sidebar-content")
                                        .track_focus(&selection.sidebar_fade.focus)
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_h(px(0.))
                                        .when_some(sidebar_opacity, |sidebar, opacity| sidebar.opacity(opacity))
                                        .when(!selection.conversation.read(cx).sidebar_open, |sidebar| {
                                            sidebar
                                            .capture_any_mouse_down(cx.listener(
                                                |view, event: &gpui::MouseDownEvent, _, _| {
                                                    if event.button == gpui::MouseButton::Left
                                                        && let Some(selection) = &view.selection
                                                    {
                                                        selection.sidebar_disclosure.hold();
                                                    }
                                                },
                                            ))
                                            .capture_any_mouse_up(cx.listener(
                                                |view, event: &gpui::MouseUpEvent, _, cx| {
                                                    if event.button == gpui::MouseButton::Left
                                                        && view.resume_sidebar_disclosure(cx)
                                                    {
                                                        cx.notify();
                                                    }
                                                },
                                            ))
                                            .on_mouse_up_out(
                                                gpui::MouseButton::Left,
                                                cx.listener(|view, _, _, cx| {
                                                    if view.resume_sidebar_disclosure(cx) {
                                                        cx.notify();
                                                    }
                                                }),
                                            )

                                            .child(self.file_search_panel(selection, window, palette, cx))
                                            .child({
                                                // Hand the Library-side props to
                                                // the file-tree pane entity and
                                                // render it as a cached child:
                                                // the backend reuses the subtree
                                                // until the pane itself is
                                                // notified, so unrelated Library
                                                // updates never rebuild its rows.
                                                // Any selection change the pane
                                                // has not yet rendered (active
                                                // file, tree, expanded set,
                                                // thumbnails, disclosure frame,
                                                // viewport, or an in-flight
                                                // drag/landing/reorder) busts it.
                                                let pane = selection.file_tree.clone();
                                                let props = pane.read(cx);
                                                let expanded_fp = expanded_folders_fingerprint(
                                                    &selection.expanded_folders,
                                                );
                                                let thumbnail_revision =
                                                    selection.file_thumbnails.revision();
                                                let viewport = window.viewport_size();
                                                let viewport_key = (
                                                    f32::from(viewport.width),
                                                    f32::from(viewport.height),
                                                );
                                                let (disclosure_target, disclosure_height) =
                                                    match sidebar_disclosure.as_ref() {
                                                        Some(frame) => match &frame.target {
                                                            DisclosureTarget::Folder(path) => {
                                                                (Some(path.clone()), Some(frame.height))
                                                            }
                                                            DisclosureTarget::Outline => (None, None),
                                                        },
                                                        None => (None, None),
                                                    };
                                                // Render stale or animating panes in this draw.
                                                // Tree mutations normally notify before rendering.
                                                let changed = props.needs_sync(
                                                    selection.tree_revision,
                                                    expanded_fp,
                                                    thumbnail_revision,
                                                    disclosure_target.as_ref(),
                                                    disclosure_height,
                                                    selection.file.as_ref(),
                                                    selection.file_drag.is_some(),
                                                    selection.entry_landing.is_some(),
                                                    selection.entry_reorder.is_some(),
                                                    selection.entry_action_focus.as_ref(),
                                                ) || props.prop_viewport.get() != viewport_key
                                                    || selection.file_drag.is_some()
                                                    || selection.entry_landing.is_some()
                                                    || selection.entry_reorder.is_some();
                                                props.prop_viewport.set(viewport_key);
                                                props.motion.replace(
                                                    sidebar_disclosure
                                                        .as_ref()
                                                        .filter(|frame| {
                                                            matches!(
                                                                frame.target,
                                                                DisclosureTarget::Folder(_)
                                                            )
                                                        })
                                                        .map(|frame| {
                                                            std::rc::Rc::new(DisclosureFrame {
                                                                target: frame.target.clone(),
                                                                height: frame.height,
                                                                extent: frame.extent,
                                                            })
                                                        }),
                                                );
                                                let pane = if changed {
                                                    pane.into_any_element()
                                                } else {
                                                    pane.cached(StyleRefinement::default().size_full())
                                                        .into_any_element()
                                                };
                                                div()
                                                    .flex_1()
                                                    .min_h(px(0.))
                                                    .overflow_hidden()
                                                    .child(pane)
                                            })
                                            .child({
                                                self.outline.read(cx).motion.replace(
                                                    sidebar_disclosure
                                                        .as_ref()
                                                        .filter(|frame| {
                                                            frame.target
                                                                == DisclosureTarget::Outline
                                                        })
                                                        .map(|frame| {
                                                            std::rc::Rc::new(DisclosureFrame {
                                                                target: frame.target.clone(),
                                                                height: frame.height,
                                                                extent: frame.extent,
                                                            })
                                                        }),
                                                );
                                                self.outline.clone()
                                            })
                                        })
                                        .when(selection.conversation.read(cx).sidebar_open, |sidebar| {
                                            sidebar.child(self.conversation_list(selection, window, palette, cx))
                                        })))
                            }),
                    )
                    .when(!collapsed, |body| {
                        body.child(self.workspace_divider(Divider::Sidebar, sidebar, palette, window, cx))
                    })
                    .child(shell),
            )
    }

    pub(super) fn versions_pane(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pane = div()
            .id("versions-pane")
            .size_full()
            .flex()
            .flex_col()
            .p(px(24.))
            .when(!cfg!(target_os = "macos"), |pane| {
                pane.pr(px(24.) + DESKTOP_SCROLLBAR_WIDTH)
            })
            .gap(px(20.))
            .child(tool_heading("Versions"));
        let retention_notice = match (selection.pruned_versions, selection.removed_orphan_archives)
        {
            (0, 0) => None,
            (pruned, orphans) => {
                let mut parts = Vec::new();
                if pruned > 0 {
                    parts.push(format!(
                        "removed {pruned} older version{} beyond the newest {}",
                        if pruned == 1 { "" } else { "s" },
                        refract_native::retention::VERSION_HISTORY_LIMIT
                    ));
                }
                if orphans > 0 {
                    parts.push(format!(
                        "cleaned up {orphans} orphaned archive{}",
                        if orphans == 1 { "" } else { "s" }
                    ));
                }
                Some(format!("Retention {}.", parts.join(" and ")))
            }
        };
        let list = div()
            .id("version-list")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        pane.children(selection.restore_error.clone())
            .children(retention_notice.map(|notice| {
                div()
                    .text_size(px(12.))
                    .text_color(rgb(palette.muted))
                    .child(notice)
            }))
            .child(match &selection.versions {
                None => list.child("Loading versions…"),
                Some(Err(error)) => list.child(format!("Couldn’t load version history: {error}")),
                Some(Ok(versions)) if versions.is_empty() => list.child("No saved versions."),
                Some(Ok(versions)) => {
                    list.children(versions.iter().enumerate().map(|(index, version)| {
                        self.version_row(
                            version,
                            versions.len() - index,
                            selection.comparisons.get(&version.id),
                            palette,
                            cx,
                        )
                    }))
                }
            })
    }
}
