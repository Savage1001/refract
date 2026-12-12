use super::*;

pub(super) const PROJECT_VIEW_WIDTH: f32 = 42.;
pub(super) const PROJECT_VIEW_HEIGHT: f32 = 30.;
pub(super) const PROJECT_VIEW_GAP: f32 = 2.;
const PROJECT_VIEW_PADDING: f32 = 2.;
const PROJECT_VIEW_BORDER: f32 = 1.;
const PROJECT_VIEW_BUTTON_RADIUS: f32 = 6.;
pub(super) const PROJECT_DATE_WIDTH: f32 = 140.;
pub(super) const PROJECT_ACTIONS_GAP: f32 = 16.;

impl Library {
    pub(super) fn projects(
        &self,
        window: &Window,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.project_query.read(cx).value().to_lowercase();
        let preview = self.project_drop_preview(&query, window, cx);
        // Record what this render paints so the drag-move handlers throttle
        // against the on-screen preview/state, not their own last notify.
        *self.catalog.project_drag_preview.borrow_mut() = preview.clone();
        *self.catalog.folder_drag_state.borrow_mut() = self.folder_drag_state(window, cx);
        let width = f32::from(window.viewport_size().width);
        let narrow = width <= 800.;
        let (padding, vertical_padding) = if narrow {
            (18., 24.)
        } else if WorkspaceLayout::compact(width) {
            (28., 28.)
        } else {
            ((width * 0.05).clamp(24., 80.), 44.)
        };
        let top_padding = if self.tab.is_some() {
            vertical_padding
        } else {
            WORKSPACE_HEADER_HEIGHT + vertical_padding
        };
        let scroll = &self.project_scroll;
        let reserve_gutter = !cfg!(target_os = "macos") && scroll.max_offset().y > px(0.);
        let gutter = if reserve_gutter {
            DESKTOP_SCROLLBAR_WIDTH
        } else {
            px(0.)
        };
        let columns = (((width - padding * 2. - f32::from(gutter)).min(1120.) + 16.) / 256.)
            .floor()
            .max(1.) as u16;
        self.project_card_bounds.measured.borrow_mut().clear();
        let page = div()
            .on_children_prepainted({
                let scroll = scroll.clone();
                move |_, window, app| {
                    let needs_gutter = !cfg!(target_os = "macos") && scroll.max_offset().y > px(0.);
                    if needs_gutter != reserve_gutter {
                        window.defer(app, |window, _| window.refresh());
                    }
                }
            })
            .size_full()
            .id("projects")
            .test_support()
            .overflow_y_scroll()
            .track_scroll(scroll)
            .on_drag_move(cx.listener(
                |library, _: &gpui::DragMoveEvent<project_drag::ProjectDrag>, window, cx| {
                    library.on_project_drag_move(window, cx);
                },
            ))
            .on_drop(
                cx.listener(|library, drag: &project_drag::ProjectDrag, window, cx| {
                    library.finish_project_drag(drag, window, cx);
                }),
            )
            .on_drag_move(cx.listener(
                |library, _: &gpui::DragMoveEvent<project_folders_view::FolderDrag>, window, cx| {
                    library.on_folder_drag_move(window, cx);
                },
            ))
            .on_drop(cx.listener(
                |library, drag: &project_folders_view::FolderDrag, window, cx| {
                    library.finish_folder_drag(drag, window, cx);
                },
            ))
            .capture_any_mouse_down(cx.listener(|library, event: &gpui::MouseDownEvent, _, _| {
                if event.button == gpui::MouseButton::Left {
                    for slide in library.catalog.folder_slides.get_mut().values_mut() {
                        slide.hold();
                    }
                }
            }))
            .capture_any_mouse_up(cx.listener(|library, event: &gpui::MouseUpEvent, _, cx| {
                if event.button == gpui::MouseButton::Left {
                    library.resume_project_folder_slide(cx);
                }
            }))
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|library, _, _, cx| library.resume_project_folder_slide(cx)),
            )
            .text_size(px(13.))
            .on_click(cx.listener(|library, _, _, cx| library.dismiss_project_menu(cx)));
        let content = div()
            .w_full()
            .max_w(px(1120.))
            .mx_auto()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(24.))
                    .mb(px(20.))
                    .child(img(REFRACT_LOGO.clone()).size(px(50.)).rounded(px(14.)))
                    .child(
                        div()
                            .text_size(px(32.))
                            .line_height(px(48.))
                            .font_weight(FontWeight::BOLD)
                            .child("Refract"),
                    ),
            )
            .child(
                div()
                    .text_size(px(28.))
                    .line_height(px(42.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tracked_label::tracked_label(
                        "Your projects",
                        if cfg!(windows) { -0.037 } else { -0.025 },
                    )),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .mb(px(11.))
                    .child(self.create_project_button("new-project", "New project", palette, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .border_y_1()
                    .border_color(rgb(palette.border))
                    .py(px(16.))
                    .child(self.project_search_field(palette))
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(6.))
                            .child(self.catalog.sort_control(palette))
                            .child(self.project_view_switch(window, palette, cx))
                            .child(self.project_library_icon_actions(palette, cx))
                            .child(self.deleted_projects_button(palette, cx)),
                    ),
            )
            .child(match &self.projects {
                Some(Ok(projects))
                    if !projects.is_empty() || !self.catalog.folders.names.is_empty() =>
                {
                    let indices = self.catalog.visible_project_indices(projects, &query);
                    let projects: Vec<&Project> =
                        indices.iter().map(|&index| &projects[index]).collect();
                    let folders =
                        self.project_folder_rows(&projects, &query, !narrow, columns, palette, window, preview.as_ref(), cx);
                    let empty = projects.is_empty() && folders.is_empty();
                    div()
                        .when(empty, |content| {
                            content.child(self.no_project_matches(palette, cx))
                        })
                        .when(!empty, |content| {
                            content
                                .when(!self.catalog.is_grid(), |content| {
                                    content.child(
                                        div()
                                            .px(px(14.))
                                            .py(px(10.))
                                            .flex()
                                            .border_b_1()
                                            .border_color(rgb(palette.border))
                                            .text_size(px(11.))
                                            .line_height(px(16.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(palette.muted))
                                            .child(
                                                div().flex_1().child(tracked_label::tracked_label(
                                                    "NAME", 0.07,
                                                )),
                                            )
                                            .when(!narrow, |header| {
                                                header.child(
                                                    div()
                                                        .debug_selector(|| {
                                                            "project-created-header".into()
                                                        })
                                                        .w(px(PROJECT_DATE_WIDTH))
                                                        .flex_none()
                                                        .mr(px(PROJECT_ACTIONS_GAP
                                                            + project_management_view::PROJECT_ACTIONS_SIZE))
                                                        .child(tracked_label::tracked_label(
                                                            "CREATED", 0.07,
                                                        )),
                                                )
                                            }),
                                    )
                                })
                                .child(
                                    div()
                                        .id("project-list")
                                        .relative()
                                        .child({
                                            let bounds = self.catalog.project_drop_area.clone();
                                            gpui::canvas(
                                                move |area, _, _| bounds.set(area),
                                                |_, (), _, _| {},
                                            )
                                            .absolute()
                                            .inset_0()
                                        })
                                        .track_focus(&self.project_list_fade.focus)
                                        .when_some(
                                            self.project_list_fade.frame(window, cx),
                                            |list, opacity| list.opacity(opacity),
                                        )
                                        .when(self.catalog.is_grid(), |list| {
                                            list.grid().grid_cols(columns).gap(px(16.)).pt(px(16.))
                                        })
                                        .children(folders)
                                        .children(self.project_scope_rows(
                                            &projects,
                                            None,
                                            !query.is_empty(),
                                            !narrow,
                                            None,
                                            preview.as_ref(),
                                            palette,
                                            cx,
                                        )),
                                )
                        })
                }
                Some(Ok(_)) => {
                    div()
                        .py_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Make space for your ideas"),
                        )
                        .child(div().text_color(rgb(palette.muted)).child(
                            "Create your first project to start writing and compiling LaTeX.",
                        ))
                        .child(self.create_project_button(
                            "start-project",
                            "Start from Scratch",
                            palette,
                            cx,
                        ))
                }
                None => div()
                    .py_6()
                    .text_color(rgb(palette.muted))
                    .child("Loading projects…"),
                Some(Err(error)) => div()
                    .py_6()
                    .text_color(rgb(palette.muted))
                    .child(format!("Couldn’t read projects: {error}")),
            });
        div()
            .relative()
            .size_full()
            .child(
                page.child(
                    div()
                        .w_full()
                        .pl(px(padding))
                        .pr(px(padding) + gutter)
                        .pt(px(top_padding))
                        .pb(px(vertical_padding))
                        .child(content),
                ),
            )
            .child(desktop_scrollbar(scroll, palette).axis(ScrollbarAxis::Vertical))
    }

    fn project_search_field(&self, palette: Palette) -> impl IntoElement {
        div()
            .debug_selector(|| "project-search".into())
            .w(px(280.))
            .max_w_full()
            .rounded_lg()
            .hover(move |style| style.bg(rgb(palette.selection)))
            .child(
                Input::new(&self.project_query)
                    .aria_label("Search projects")
                    .appearance(false)
                    .tab_index(1)
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .h(px(36.))
                    .prefix(
                        svg()
                            .path("refract/search.svg")
                            .size(px(18.))
                            .text_color(rgb(palette.muted)),
                    ),
            )
    }

    fn no_project_matches(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .py_6()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("No projects found"),
            )
            .child(
                div()
                    .text_color(rgb(palette.muted))
                    .child("Try a different search or clear your filter."),
            )
            .child(workspace_tools::tool_button(
                "clear-project-search",
                "Clear search",
                false,
                palette,
                cx,
                |library, window, cx| {
                    library.project_query.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                },
            ))
    }

    fn project_view_switch(
        &self,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let position = if let Some(position) = self.project_view_slide_position(window, cx) {
            window.request_animation_frame();
            position
        } else if self.catalog.is_grid() {
            1.
        } else {
            0.
        };
        if let Some(slide) = self.project_view_slide.get() {
            self.project_card_bounds
                .rendered_mix
                .set(slide.cards_fraction(cx.background_executor().now()));
        }
        let offset = position * (PROJECT_VIEW_WIDTH + PROJECT_VIEW_GAP);
        div()
            .p(px(PROJECT_VIEW_PADDING))
            .border(px(PROJECT_VIEW_BORDER))
            .border_color(rgb(palette.border))
            .rounded(px(PROJECT_VIEW_BUTTON_RADIUS
                + PROJECT_VIEW_PADDING
                + PROJECT_VIEW_BORDER))
            .child(
                div()
                    .relative()
                    .flex()
                    .gap(px(PROJECT_VIEW_GAP))
                    .child(
                        div()
                            .id("project-view-highlight")
                            .debug_selector(|| "project-view-highlight".into())
                            .absolute()
                            .top(px(0.))
                            .left(px(offset))
                            .w(px(PROJECT_VIEW_WIDTH))
                            .h(px(PROJECT_VIEW_HEIGHT))
                            .rounded(px(PROJECT_VIEW_BUTTON_RADIUS))
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .bg(rgb(palette.surface))
                            .shadow_sm(),
                    )
                    .child(self.view_toggle(false, "List", palette, cx))
                    .child(self.view_toggle(true, "Grid", palette, cx)),
            )
    }

    fn view_toggle(
        &self,
        grid: bool,
        label: &'static str,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let icon = if grid {
            "refract/grid.svg"
        } else {
            "refract/list.svg"
        };
        div()
            .id(label)
            .group(label)
            .role(gpui::Role::Button)
            .aria_label(if grid { "Grid view" } else { "List view" })
            .aria_toggled(if self.catalog.is_grid() == grid {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .debug_selector(|| label.to_owned())
            .tab_index(1)
            .cursor_pointer()
            .rounded(px(PROJECT_VIEW_BUTTON_RADIUS))
            .border_1()
            .border_color(gpui::transparent_black())
            .w(px(PROJECT_VIEW_WIDTH))
            .h(px(PROJECT_VIEW_HEIGHT))
            .flex()
            .items_center()
            .justify_center()
            .focus_visible(move |style| style.border_color(rgb(palette.muted)))
            .child(
                svg()
                    .path(icon)
                    .size(px(18.))
                    .text_color(rgb(if self.catalog.is_grid() == grid {
                        palette.text
                    } else {
                        palette.muted
                    }))
                    .id("icon")
                    .group_hover(label, move |style| style.text_color(rgb(palette.text))),
            )
            .on_click(cx.listener(move |library, _, window, cx| {
                library.change_library_view(grid, window, cx);
            }))
            .on_key_down(
                cx.listener(move |library, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                        library.change_library_view(grid, window, cx);
                    }
                }),
            )
    }

    /// Re-render only when the project drop preview actually changes; the
    /// drag view itself follows the cursor without a library re-render.
    /// Compared against the preview recorded during the last render, so a
    /// redraw that repainted mid-drag is accounted for.
    fn on_project_drag_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.project_query.read(cx).value().to_lowercase();
        let preview = self.project_drop_preview(&query, window, cx);
        let mut recorded = self.catalog.project_drag_preview.borrow_mut();
        if preview != *recorded {
            *recorded = preview;
            cx.notify();
        }
    }

    /// Re-render only when the lifted folder card moves or a drop target
    /// (reorder gap, nesting highlight, root slot) changes.
    fn on_folder_drag_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.folder_drag_state(window, cx);
        let mut recorded = self.catalog.folder_drag_state.borrow_mut();
        if state != *recorded {
            *recorded = state;
            cx.notify();
        }
    }

    pub(super) fn resume_project_folder_slide(&mut self, cx: &mut Context<Self>) {
        let mut resumed = false;
        for slide in self.catalog.folder_slides.get_mut().values_mut() {
            resumed |= slide.resume(cx);
        }
        if resumed {
            cx.notify();
        }
    }

    fn project_view_slide_position(&self, window: &Window, cx: &App) -> Option<f32> {
        let slide = self.project_view_slide.get()?;
        if !cx.reduce_motion()
            && window.is_visible()
            && slide.grid == self.catalog.is_grid()
            && let Some(progress) =
                workspace_motion::layout_progress(slide.start, cx.background_executor().now())
        {
            return Some(slide.highlight_from + (slide.target() - slide.highlight_from) * progress);
        }
        self.project_view_slide.set(None);
        None
    }

    pub(super) fn change_library_view(
        &mut self,
        grid: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.catalog.is_grid() != grid {
            self.catalog.folder_slides.get_mut().clear();
            let slide = if !cx.reduce_motion() && window.is_visible() {
                let now = cx.background_executor().now();
                let previous = if grid { 0. } else { 1. };
                let cards_from = self
                    .project_view_slide
                    .get()
                    .map_or(previous, |_| self.project_card_bounds.rendered_mix.get());
                let highlight_from = self
                    .project_view_slide_position(window, cx)
                    .unwrap_or(previous);
                Some(ProjectViewSlide {
                    start: now,
                    highlight_from,
                    cards_from,
                    grid,
                })
            } else {
                None
            };
            self.project_view_slide.set(slide);
            self.project_card_origins.clear();
            if slide.is_some() {
                self.project_card_origins =
                    std::mem::take(&mut *self.project_card_bounds.measured.borrow_mut());
            }
            self.project_list_fade.restart(window, cx);
            self.set_library_grid(grid, cx);
        }
    }

    pub(super) fn project_row(
        &self,
        project: &Project,
        show_date: bool,
        folder_expanded: Option<bool>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let card = self.project_card(project, show_date, folder_expanded, None, palette, cx);
        if folder_expanded == Some(false) {
            return card;
        }
        let key = CardKey::Project(project.id.clone());
        let motion = self
            .project_card_motion(&key)
            .map(|(progress, morph, from)| {
                (
                    progress,
                    from,
                    MovingCard::Project(self.project_card(
                        project,
                        show_date,
                        folder_expanded,
                        Some(morph),
                        palette,
                        cx,
                    )),
                )
            });
        TransitioningCard {
            key,
            card,
            motion,
            geometry: self.project_card_bounds.clone(),
            scroll: self.project_scroll.clone(),
        }
        .into_any_element()
    }

    pub(super) fn project_card_motion(
        &self,
        key: &CardKey,
    ) -> Option<(ProjectCardMorph, ProjectCardMorph, Bounds<Pixels>)> {
        let slide = self.project_view_slide.get()?;
        let from = *self.project_card_origins.get(key)?;
        let mix = self.project_card_bounds.rendered_mix.get();
        let (progress, morph) = ProjectCardMorph::between(slide.cards_from, mix, slide.target());
        Some((progress, morph, from))
    }

    fn project_card(
        &self,
        project: &Project,
        show_date: bool,
        folder_expanded: Option<bool>,
        transition: Option<ProjectCardMorph>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let grid = self.catalog.is_grid();
        let interactive = folder_expanded.unwrap_or(true);
        let date = project.created_utc.map(|created| {
            created
                .with_timezone(&chrono::Local)
                .format("%-m/%-d/%Y")
                .to_string()
        });

        let resting_list = transition.is_none() && !grid;
        let resting_grid = transition.is_none() && grid;
        let content = transition
            .map(|morph| ProjectCardContent::new(morph, show_date, folder_expanded.is_some()));
        let vertical = transition.map_or(if grid { 1. } else { 0. }, |morph| morph.vertical);
        let thumbnail = self.thumbnails.image(&project.id, vertical, palette);
        let icon_height = if thumbnail.is_some() {
            48. + 12. * vertical
        } else {
            50.
        };
        let project_icon = thumbnail
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|| {
                div()
                    .flex()
                    .flex_none()
                    .justify_center()
                    .items_center()
                    .w(px(40.))
                    .h(px(50.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(rgb(palette.input_border))
                    .bg(rgb(palette.surface))
                    .text_color(rgb(palette.muted))
                    .font_family(monospace_font())
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("TEX")
                    .into_any_element()
            });

        let row = div()
            .id(SharedString::from(project.id.clone()))
            .flex()
            .rounded_lg()
            .border_b_1()
            .border_color(rgb(palette.border))
            .when(transition.is_none(), |row| {
                row.min_h(project_tile_height(grid))
            })
            .when(resting_list, |row| {
                row.items_center()
                    .gap(px(16.))
                    .px(px(14.))
                    // Account for the folder panel's right border in the Created column.
                    .when(folder_expanded.is_some(), |row| row.pr(px(13.)))
                    .py(px(12.))
            })
            .when(resting_grid, |row| {
                row.relative()
                    .flex_col()
                    .justify_between()
                    .gap(px(20.))
                    .p(px(20.))
                    .border_1()
                    .bg(rgb(palette.surface))
            })
            .when_some(transition, |row, morph| {
                let mut row = row
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .bg(gpui::Hsla::from(rgb(palette.surface)).opacity(morph.horizontal));
                let edge = Some(px(morph.horizontal).into());
                let border = &mut row.style().border_widths;
                border.top = edge;
                border.left = edge;
                border.right = edge;
                row
            })
            .child(
                div()
                    .flex()
                    .min_w(px(0.))
                    .when(resting_grid, |body| body.w_full().flex_none().gap(px(16.)))
                    .when(resting_list, |body| body.flex_1().gap(px(14.)))
                    .when_some(content.as_ref(), |body, layout| {
                        layout.body(body, icon_height)
                    })
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("project-icon/{}", project.id)))
                            .test_support()
                            .flex_none()
                            .when(!resting_list, |icon| icon.self_start())
                            .child(project_icon),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex()
                            .flex_1()
                            .flex_col()
                            .when(transition.is_some(), |name| name.max_h_full())
                            .child(
                                div()
                                    .id(SharedString::from(format!("project-title/{}", project.id)))
                                    .test_support()
                                    .when(!resting_grid && vertical <= 0.5, |name| name.truncate())
                                    .when(transition.is_some(), |name| {
                                        name.min_h(px(0.)).overflow_hidden()
                                    })
                                    .text_size(px(14.))
                                    .line_height(px(21.))
                                    .font_weight(FontWeight(550.))
                                    .child(project.name.clone()),
                            )
                            .when(grid || transition.is_some(), |name| {
                                name.child(
                                    div()
                                        .mt(px(6.))
                                        .when(transition.is_some(), |hint| {
                                            hint.mt(px(6. * vertical))
                                                .h(px(18. * vertical))
                                                .flex_shrink_0()
                                                .overflow_hidden()
                                                .opacity(vertical)
                                        })
                                        .text_size(px(12.))
                                        .line_height(px(18.))
                                        .text_color(rgb(palette.muted))
                                        .child("Open project →"),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(PROJECT_ACTIONS_GAP))
                    .when(resting_grid, |footer| footer.w_full().justify_between())
                    .when_some(content.as_ref(), |footer, layout| layout.footer(footer))
                    .id(SharedString::from(format!("project-footer/{}", project.id)))
                    .test_support()
                    .when_some(content.as_ref(), |footer, layout| {
                        footer.child(
                            div()
                                .flex_basis(px(0.))
                                .flex_grow(1. - layout.footer_spread()),
                        )
                    })
                    .when(show_date, |footer| {
                        footer.child(
                            div()
                                .debug_selector(|| format!("project-created-{}", project.id))
                                .id(SharedString::from(format!(
                                    "project-created-{}",
                                    project.id
                                )))
                                .test_support()
                                .when(resting_list, |date| {
                                    date.w(px(PROJECT_DATE_WIDTH)).flex_none()
                                })
                                .when_some(transition, |date, morph| {
                                    date.w(morph.date_width()).flex_none()
                                })
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(rgb(palette.muted))
                                .children(date),
                        )
                    })
                    .when(show_date, |footer| {
                        footer.when_some(content.as_ref(), |footer, layout| {
                            footer.child(
                                div()
                                    .min_w(px(PROJECT_ACTIONS_GAP))
                                    .flex_basis(px(PROJECT_ACTIONS_GAP))
                                    .flex_grow(layout.footer_spread()),
                            )
                        })
                    })
                    .when(interactive, |footer| {
                        footer.child(self.project_actions(project, palette, cx))
                    })
                    .when(!interactive, |footer| {
                        footer.child(Self::project_actions_icon(palette))
                    })
                    .when(!show_date, |footer| {
                        footer.when_some(content.as_ref(), |footer, layout| {
                            footer.child(div().flex_basis(px(0.)).flex_grow(layout.footer_spread()))
                        })
                    }),
            );
        if !interactive {
            return row.into_any_element();
        }

        let keyboard_project = project.clone();
        let click_project = project.clone();
        let middle_project = project.clone();
        let accessible_project = project.clone();
        let accessible_library = cx.weak_entity();
        let drag_library = cx.weak_entity();
        row.on_drag(
            project_drag::ProjectDrag::new(project, self.thumbnails.preview(&project.id), palette),
            move |drag, offset, _, cx| {
                let view = drag.lift(offset, cx.background_executor().now(), !cx.reduce_motion());
                let lift = std::rc::Rc::downgrade(&view.lift);
                let preview = cx.new(|_| view);
                let _ = drag_library.update(cx, |library, cx| {
                    library.catalog.project_lift = lift;
                    library.catalog.project_drop_slot.set(None);
                    library.catalog.project_landing = None;
                    *library.catalog.project_drag_preview.borrow_mut() = None;
                    cx.notify();
                });
                preview
            },
        )
        .test_support()
        .role(gpui::Role::Button)
        .aria_label(format!("Open {}", project.name))
        .track_focus(&self.project_focus[&project.id].open)
        .cursor(grab_cursor())
        .when(self.keyboard_focus, |row| {
            row.focus(move |style| style.border_color(rgb(palette.focus)))
        })
        .hover(move |style| style.bg(rgb(palette.selection)))
        // Middle-click opens the project in a background tab without
        // switching (like a browser link). Bubble phase on the middle
        // button only: GPUI clicks activate on the left button, so a
        // middle press cannot also become a normal activating click,
        // and descendants (the `...` actions button) can stop it.
        .on_mouse_down(
            gpui::MouseButton::Middle,
            cx.listener(move |library, _event: &gpui::MouseDownEvent, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
                library.open_project_in_background(middle_project.clone(), window, cx);
            }),
        )
        .on_click(
            cx.listener(move |library, event: &gpui::ClickEvent, window, cx| {
                library.keyboard_focus = event.is_keyboard();
                library.open_project(click_project.clone(), window, cx);
            }),
        )
        .on_a11y_action(gpui::accesskit::Action::Click, move |_, window, app| {
            let _ = accessible_library.update(app, |library, cx| {
                library.keyboard_focus = true;
                library.open_project(accessible_project.clone(), window, cx);
            });
        })
        .on_key_down(
            cx.listener(move |library, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.open_project(keyboard_project.clone(), window, cx);
                }
            }),
        )
        .into_any_element()
    }
}
