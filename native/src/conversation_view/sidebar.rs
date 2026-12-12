use super::*;

impl Library {
    pub(crate) fn project_sidebar_tabs(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let chats_open = selection.conversation.read(cx).sidebar_open;
        div()
            .flex()
            .items_center()
            .flex_none()
            .gap_1()
            .pb(px(6.))
            .border_b_1()
            .border_color(rgb(palette.border))
            .children(
                [("files-tab", "Files", false), ("chats-tab", "Chats", true)]
                    .into_iter()
                    .map(|(id, title, chats)| {
                        let active = chats == chats_open;
                        chat_button(id, palette, cx, move |library, window, cx| {
                            library.switch_project_sidebar(chats, window, cx);
                        })
                        .aria_label(title)
                        .aria_toggled(if active {
                            gpui::Toggled::True
                        } else {
                            gpui::Toggled::False
                        })
                        .px_2()
                        .py(px(6.))
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .when(active, |button| {
                            button
                                .bg(rgb(palette.selection))
                                .text_color(rgb(palette.text))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .child(title)
                    }),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .gap(px(6.))
                    .child(self.add_items_button(palette, cx))
                    .child(self.deleted_files_button(palette, cx)),
            )
    }

    pub(super) fn change_chat_sidebar(
        &mut self,
        id: &ConversationId,
        action: ChatSidebarAction<'_>,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        match update_chat_sidebar(&self.projects_dir, &selection.project, id, action) {
            Ok(()) => self.refresh_conversation_list(cx),
            Err(error) => {
                selection.conversation.update(cx, |pane, _| {
                    pane.chat_drop_origin = None;
                    pane.error = Some(format!("Could not update chat order. {error}"));
                });
                cx.notify();
            }
        }
    }

    pub(crate) fn conversation_list(
        &self,
        selection: &Selection,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pane = selection.conversation.read(cx);
        let list = div()
            .id("chat-list")
            .pt(px(8.))
            .flex_1()
            .min_h(px(0.))
            .relative()
            .overflow_y_scroll()
            .track_scroll(&pane.chat_list_scroll);
        let now = chrono::Local::now();
        let lift = pane.chat_lift.upgrade().filter(|lift| {
            let valid = pane.list_task.is_none()
                && lift.drag.project_sequence == self.project_open_sequence
                && pane.rows.as_ref().is_some_and(|rows| {
                    rows.as_ref()
                        .is_ok_and(|rows| lift.drag.layout.matches(rows))
                });
            if !valid {
                lift.gap.set(None);
            }
            valid
        });
        match &pane.rows {
            None => list.child("Loading chats…"),
            Some(Err(error)) => list.child(format!("Couldn’t list chats. {error}")),
            Some(Ok(rows)) => {
                let landing = lift
                    .as_ref()
                    .and_then(|lift| lift.landing(window, &pane.chat_list_scroll));
                let sections = ChatSection::ALL;
                let animate = !cx.reduce_motion() && window.is_visible();
                pane.chat_card_positions
                    .borrow_mut()
                    .retain(|id, _| rows.iter().any(|row| &row.summary.id == id));
                let has_pinned = ChatSection::Pinned.rows(rows).next().is_some();
                let first_pin_drag = !has_pinned && lift.is_some();
                let visible = has_pinned
                    || (first_pin_drag
                        && landing.is_some_and(|(section, _)| section == ChatSection::Pinned));
                let frame_time = cx.background_executor().now();
                let target = if visible { 1. } else { 0. };
                let previous = pane.chat_section_motion.get();
                let motion = previous
                    .filter(|motion| motion.visible == visible)
                    .unwrap_or_else(|| ChatSectionMotion {
                        visible,
                        from: previous.map_or(target, |motion| motion.progress(frame_time)),
                        start: frame_time,
                    });
                let progress = if first_pin_drag || cx.reduce_motion() || !window.is_visible() {
                    pane.chat_section_motion.set(Some(ChatSectionMotion {
                        from: target,
                        ..motion
                    }));
                    target
                } else {
                    pane.chat_section_motion.set(Some(motion));
                    let progress = motion.progress(frame_time);
                    if progress != target {
                        window.request_animation_frame();
                    }
                    progress
                };
                let layout = Rc::new(ChatListLayout {
                    headers: Default::default(),
                    drafts: rows
                        .iter()
                        .filter(|row| row.summary.draft_preview.is_some())
                        .map(|row| row.summary.id.clone())
                        .collect(),
                    rows: sections.map(|section| {
                        section
                            .rows(rows)
                            .map(|row| (row.summary.id.clone(), Cell::default()))
                            .collect()
                    }),
                });
                list.on_drag_move(cx.listener(|_, _: &gpui::DragMoveEvent<ChatDrag>, _, cx| {
                    cx.notify();
                }))
                .capture_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && cx.stop_active_drag(window) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_drop(cx.listener(|library, drag: &ChatDrag, window, cx| {
                    library.finish_chat_drag(drag, window, cx);
                }))
                .when(
                    rows.iter().any(|row| row.summary.draft_preview.is_some()),
                    |list| {
                        list.child(
                            div()
                                .id("drafts-section")
                                .debug_selector(|| "chat-section/Drafts".into())
                                .px_2()
                                .py_1()
                                .text_sm()
                                .text_color(rgb(palette.muted))
                                .child("Drafts"),
                        )
                        .children(
                            rows.iter()
                                .filter(|row| row.summary.draft_preview.is_some())
                                .map(|row| {
                                    self.conversation_row(
                                        pane,
                                        row,
                                        now,
                                        window,
                                        palette,
                                        ChatCardMode::Plain,
                                        cx,
                                    )
                                }),
                        )
                    },
                )
                .children(sections.map(|section| {
                    let label = section.label();
                    let active = landing.is_some_and(|(target, _)| target == section);
                    let header_layout = layout.clone();
                    let mut section_view = div().child(
                        div()
                            .id(label)
                            .when(section == ChatSection::Pinned, |header| {
                                header.debug_selector(|| "chat-pin-drop-zone".into())
                            })
                            .relative()
                            .h(px(if section == ChatSection::Pinned {
                                if first_pin_drag {
                                    CHAT_SECTION_HEADER_HEIGHT
                                } else {
                                    (CHAT_SECTION_HEADER_HEIGHT * progress).max(8.)
                                }
                            } else {
                                CHAT_SECTION_HEADER_HEIGHT * progress
                            }))
                            .overflow_hidden()
                            .when(
                                lift.is_some() && (section == ChatSection::Pinned || progress > 0.),
                                |header| {
                                    header.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .left_0()
                                            .right_0()
                                            .h(px(1.))
                                            .bg(rgb(palette.accent)),
                                    )
                                },
                            )
                            .when(progress > 0., |header| {
                                header.child(
                                    div()
                                        .h_full()
                                        .overflow_hidden()
                                        .debug_selector(move || format!("chat-section/{label}"))
                                        .child(
                                            div()
                                                .px_2()
                                                .h(px(CHAT_SECTION_HEADER_HEIGHT))
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(if active {
                                                    palette.accent
                                                } else {
                                                    palette.muted
                                                }))
                                                .opacity(progress)
                                                .child(label),
                                        ),
                                )
                            })
                            .child(
                                canvas(
                                    move |bounds, _, _| {
                                        header_layout.headers[section as usize].set(bounds)
                                    },
                                    |_, (), _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            ),
                    );
                    let gap = landing
                        .filter(|(target, _)| *target == section)
                        .map(|(_, index)| index);
                    let mut visible_index = 0;
                    for (index, row) in section.rows(rows).enumerate() {
                        if lift
                            .as_ref()
                            .is_some_and(|lift| lift.drag.id() == &row.summary.id)
                        {
                            continue;
                        }
                        if gap == Some(visible_index) {
                            section_view = section_view.child(chat_drop_gap(
                                lift.as_ref().unwrap().clone(),
                                (section, visible_index),
                                &pane.chat_list_scroll,
                                palette,
                                animate,
                            ));
                        }
                        section_view = section_view.child(SlidingCard {
                            card: self
                                .conversation_row(
                                    pane,
                                    row,
                                    now,
                                    window,
                                    palette,
                                    if lift.is_some() {
                                        ChatCardMode::Plain
                                    } else {
                                        ChatCardMode::Draggable(ChatDrag {
                                            project_sequence: self.project_open_sequence,
                                            layout: layout.clone(),
                                            section,
                                            index,
                                        })
                                    },
                                    cx,
                                )
                                .into_any_element(),
                            position: pane
                                .chat_card_positions
                                .borrow_mut()
                                .entry(row.summary.id.clone())
                                .or_default()
                                .clone(),
                            held_top: pane
                                .chat_drop_origin
                                .as_ref()
                                .filter(|(id, _)| id == &row.summary.id)
                                .map(|(_, top)| *top),
                            scroll: pane.chat_list_scroll.clone(),
                            animate,
                        });
                        visible_index += 1;
                    }
                    if gap == Some(visible_index) {
                        section_view = section_view.child(chat_drop_gap(
                            lift.as_ref().unwrap().clone(),
                            (section, visible_index),
                            &pane.chat_list_scroll,
                            palette,
                            animate,
                        ));
                    }
                    section_view
                }))
                .when_some(lift.as_ref(), |list, lift| {
                    let row = rows
                        .iter()
                        .find(|row| &row.summary.id == lift.drag.id())
                        .unwrap();
                    let action = landing
                        .and_then(|(target, _)| (target != lift.drag.section).then_some(target));
                    list.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .w_full()
                            .child(VerticallyLiftedCard {
                                card: Some(
                                    self.conversation_row(
                                        pane,
                                        row,
                                        now,
                                        window,
                                        palette,
                                        ChatCardMode::Lifted { action },
                                        cx,
                                    )
                                    .into_any_element(),
                                ),
                                grab_y: lift.grab_y,
                                clip: true,
                            }),
                    )
                })
            }
        }
    }

    fn finish_chat_drag(&mut self, drag: &ChatDrag, window: &Window, cx: &mut Context<Self>) {
        if drag.project_sequence != self.project_open_sequence {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(lift) = pane.chat_lift.upgrade() else {
            return;
        };
        if pane.list_task.is_some()
            || !pane
                .rows
                .as_ref()
                .is_some_and(|rows| rows.as_ref().is_ok_and(|rows| drag.layout.matches(rows)))
        {
            return;
        }
        if !pane
            .chat_list_scroll
            .bounds()
            .contains(&window.mouse_position())
        {
            return;
        }
        // With an empty Pinned section, its preview must not capture a release in Recent.
        let landing = if drag.layout.rows[ChatSection::Pinned as usize].is_empty() {
            lift.landing(window, &pane.chat_list_scroll)
        } else {
            lift.gap.get().map(|gap| gap.landing)
        };
        let Some((section, index)) = landing else {
            return;
        };
        let others = drag.layout.rows[section as usize]
            .iter()
            .filter(|(id, _)| id != drag.id())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        let action = match section {
            ChatSection::Pinned if others.is_empty() => ChatSidebarAction::PinFirst,
            ChatSection::Pinned => others
                .get(index)
                .map_or(ChatSidebarAction::PinLast, ChatSidebarAction::PinBefore),
            ChatSection::Recent => ChatSidebarAction::ArrangeRecent(&others, index),
        };
        let viewport = pane.chat_list_scroll.bounds();
        let top = (window.mouse_position().y - lift.grab_y).clamp(
            viewport.top(),
            (viewport.bottom() - lift.height).max(viewport.top()),
        );
        let target = top - pane.chat_list_scroll.offset().y;
        if section == drag.section && index == drag.index {
            pane_entity.update(cx, |pane, cx| {
                pane.seed_chat_drop(drag.id().clone(), target, cx.background_executor().now())
            });
            return;
        }
        pane_entity.update(cx, |pane, _| {
            pane.chat_drop_origin = Some((drag.id().clone(), target));
        });
        self.change_chat_sidebar(drag.id(), action, cx);
    }

    // GPUI render helper: the row, pane, clock, and window pieces it paints
    // with are all supplied by the one parent render pass.
    #[allow(clippy::too_many_arguments)]
    fn conversation_row(
        &self,
        pane: &ConversationPane,
        row: &ConversationRow,
        now: chrono::DateTime<chrono::Local>,
        window: &Window,
        palette: Palette,
        mode: ChatCardMode,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = &row.summary.id;
        let row_id = SharedString::from(format!("chat-row/{}", id.as_str()));
        let row_div = div().id(row_id).mb(px(8.)).flex().items_center();
        if let Some(draft) = pane.draft.as_ref().filter(|draft| &draft.id == id) {
            return row_div
                .capture_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        library.finish_conversation_name(false, true, window, cx);
                    }
                }))
                .child(Input::new(&draft.input));
        }
        let (drag, action, lifted) = match mode {
            ChatCardMode::Plain => (None, None, false),
            ChatCardMode::Draggable(drag) => (Some(drag), None, false),
            ChatCardMode::Lifted { action } => (None, action, true),
        };
        let open = id.clone();
        let title_job = pane.title_jobs.get(id);
        let shimmer = title_job
            .filter(|_| !cx.reduce_motion() && window.is_visible())
            .map(|job| {
                window.request_animation_frame();
                job.started_at
            });
        let active = pane.active == *id;
        let header = div()
            .flex()
            .items_center()
            .gap(px(7.))
            .pr(px(26.))
            .when(row.summary.draft_preview.is_some(), |header| {
                header.child(
                    Icon::empty()
                        .path("refract/pencil.svg")
                        .text_color(rgb(palette.warning)),
                )
            })
            .child(
                div()
                    .size(px(CHAT_CARD_ACTION_SIZE))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(row.summary.provider.map(|provider| {
                        models::provider_logo(provider, CHAT_CARD_LOGO_SIZE, palette)
                            .when(active, |logo| {
                                logo.debug_selector(|| "active-chat-logo".into())
                            })
                    })),
            )
            .when(
                ChatSection::of(row) == ChatSection::Pinned && action.is_none(),
                |header| {
                    header.child(
                        Icon::empty()
                            .path("refract/pin.svg")
                            .size(px(12.))
                            .text_color(rgb(palette.muted)),
                    )
                },
            )
            .child(div().flex_1())
            .when(!lifted, |header| {
                header.children(
                    row.summary
                        .last_activity
                        .map(|activity| div().flex_none().child(chat_timestamp(activity, now))),
                )
            })
            .when_some(action, |header, target| {
                header.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_color(rgb(palette.accent))
                        .child(Icon::empty().path("refract/pin.svg").size(px(12.)))
                        .child(if target == ChatSection::Pinned {
                            "Pin"
                        } else {
                            "Unpin"
                        }),
                )
            });
        let geometry = drag
            .as_ref()
            .map(|drag| (drag.layout.clone(), drag.section, drag.index));
        row_div
            .relative()
            .rounded(px(12.))
            .border_1()
            .border_color(rgb(if active {
                palette.input_border
            } else {
                palette.border
            }))
            .bg(rgb(if active {
                palette.selection
            } else {
                palette.surface
            }))
            .child(
                chat_button("open-chat", palette, cx, move |library, window, cx| {
                    if !cx.has_active_drag()
                        && (active || !library.block_chat_switch(window, cx))
                        && library.entry_write_task.is_none()
                    {
                        library.load_chat(open.clone(), true, window, cx);
                    }
                })
                .when_some(drag, |button, drag| {
                    let layout = drag.layout.clone();
                    let section = drag.section;
                    let index = drag.index;
                    let grab_y = pane.chat_grab_y.clone();
                    let press_y = grab_y.clone();
                    let library = cx.entity().downgrade();
                    button
                        .cursor(crate::grab_cursor())
                        .on_mouse_down(MouseButton::Left, move |event, _, _| {
                            press_y.set(
                                event.position.y
                                    - layout.rows[section as usize][index].1.get().top(),
                            );
                        })
                        .on_drag(drag, move |drag, _, _, cx| {
                            let lift = library
                                .update(cx, |library, cx| {
                                    if library.project_open_sequence != drag.project_sequence {
                                        return None;
                                    }
                                    let pane_entity =
                                        library.selection.as_ref()?.conversation.clone();
                                    let lift = Rc::new(ChatLift {
                                        drag: drag.clone(),
                                        grab_y: grab_y.get(),
                                        height: drag.layout.rows[drag.section as usize][drag.index]
                                            .1
                                            .get()
                                            .size
                                            .height,
                                        scroll_y: pane_entity.read(cx).chat_list_scroll.offset().y,
                                        section: Cell::new(drag.section),
                                        gap: Cell::default(),
                                        gap_position: Rc::default(),
                                    });
                                    let weak = Rc::downgrade(&lift);
                                    pane_entity.update(cx, |pane, _| {
                                        pane.chat_lift = weak;
                                    });
                                    cx.notify();
                                    Some(lift)
                                })
                                .ok()
                                .flatten();
                            cx.new(|_| ChatDragView { _lift: lift })
                        })
                })
                .aria_label(row.summary.title.clone())
                .debug_selector({
                    let id = id.clone();
                    move || format!("open-chat/{}", id.as_str())
                })
                .flex_1()
                .min_w(px(0.))
                .rounded(px(12.))
                .px(px(12.))
                .pt(px(CHAT_CARD_TOP_INSET))
                .pb(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(header)
                .child(chat_card_title(
                    row.summary
                        .draft_preview
                        .clone()
                        .unwrap_or_else(|| row.summary.title.clone()),
                    palette,
                    shimmer,
                )),
            )
            .when(!lifted, |row_div| {
                row_div.child(self.chat_actions(row, active, title_job.is_some(), cx))
            })
            .when_some(geometry, |row, (layout, section, index)| {
                row.child(
                    canvas(
                        move |bounds, _, _| layout.rows[section as usize][index].1.set(bounds),
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(-1.))
                    .bottom(px(-1.)),
                )
            })
    }

    fn confirm_delete_chat(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.conversation.read(cx).active == id)
            && self.block_chat_switch(window, cx)
        {
            return;
        }
        let sequence = self.project_open_sequence;
        let answer = crate::prompt_view::open(
            window,
            cx,
            "Delete chat?",
            Some("This permanently deletes the saved conversation and its draft."),
            "Delete chat",
            Some("Cancel"),
        );
        cx.spawn_in(window, async move |library, cx| {
            if answer.recv().await == Ok(true) {
                let _ = library.update_in(cx, |library, window, cx| {
                    if library.project_open_sequence == sequence {
                        library.delete_chat(id, window, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn delete_chat(&mut self, id: ConversationId, window: &mut Window, cx: &mut Context<Self>) {
        let writable = !self.busy(WriteLane::PROJECT_READY) && !self.has_pending_navigation();
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let busy = !writable || pane.load_task.is_some() || pane.running.is_some();
        let was_active = pane.active == id;
        if busy {
            pane_entity.update(cx, |pane, cx| {
                pane.error = Some("Wait for the current operation before deleting a chat.".into());
                cx.notify();
            });
            cx.notify();
            return;
        }
        match delete_conversation(&self.projects_dir, &selection.project, &id) {
            Ok(()) => {
                pane_entity.update(cx, |pane, cx| {
                    pane.error = None;
                    pane.title_jobs.remove(&id);
                    if pane.active == id {
                        pane.composer = None;
                    }
                    cx.notify();
                });
                if was_active {
                    self.load_project_conversation(ConversationId::default(), window, cx);
                }
                self.refresh_conversation_list(cx);
            }
            Err(error) => {
                pane_entity.update(cx, |pane, cx| {
                    pane.error = Some(format!("Could not delete chat. {error}"));
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    fn chat_actions(
        &self,
        row: &ConversationRow,
        active: bool,
        generating: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui_component::{
            Sizable,
            button::{Button, ButtonVariants},
            menu::{DropdownMenu, PopupMenuItem},
        };
        let id = row.summary.id.clone();
        let library = cx.weak_entity();
        let pinned = row.summary.pin_order.is_some();
        let sequence = self.project_open_sequence;
        div()
            .id("chat-actions-wrapper")
            .debug_selector(move || {
                if active {
                    "active-chat-actions".into()
                } else {
                    "chat-actions".into()
                }
            })
            .absolute()
            .top(px(CHAT_CARD_TOP_INSET))
            .right(px(8.))
            .child(
                Button::new("chat-actions")
                    .cursor_pointer()
                    .track_focus(&row.rename_focus)
                    .ghost()
                    .small()
                    .size(px(CHAT_CARD_ACTION_SIZE))
                    .icon(Icon::empty().path("refract/ellipsis.svg"))
                    .accessibility_label(format!("Actions for {}", row.summary.title))
                    .tooltip("Chat actions")
                    .on_click(|_, _, app| app.stop_propagation())
                    .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, app| {
                        let red = rgb(Palette::for_theme(app).error);
                        let rename = id.clone();
                        let regenerate = id.clone();
                        let delete = id.clone();
                        let delete_library = library.clone();
                        let rename_library = library.clone();
                        let regenerate_library = library.clone();
                        let pin = id.clone();
                        let pin_library = library.clone();
                        menu.item(
                            PopupMenuItem::new(if pinned { "Unpin chat" } else { "Pin chat" })
                                .icon(Icon::empty().path("refract/pin.svg"))
                                .on_click(move |_, _, app| {
                                    let _ = pin_library.update(app, |library, cx| {
                                        let action = if pinned {
                                            ChatSidebarAction::Unpin
                                        } else {
                                            ChatSidebarAction::PinFirst
                                        };
                                        if library.project_open_sequence == sequence {
                                            library.change_chat_sidebar(&pin, action, cx);
                                        }
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Rename")
                                .icon(Icon::empty().path("refract/pencil.svg"))
                                .on_click(move |_, window, app| {
                                    let _ = rename_library.update(app, |library, cx| {
                                        library.edit_conversation_name(rename.clone(), window, cx);
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Regenerate title")
                                .icon(Icon::empty().path("refract/compile.svg"))
                                .disabled(generating)
                                .on_click(move |_, window, app| {
                                    let _ = regenerate_library.update(app, |library, cx| {
                                        library.generate_chat_title(
                                            regenerate.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::element(move |_, _| {
                                div().text_color(red).child("Delete chat")
                            })
                            .icon(Icon::empty().path("refract/trash.svg").text_color(red))
                            .on_click(move |_, window, app| {
                                let _ = delete_library.update(app, |library, cx| {
                                    library.confirm_delete_chat(delete.clone(), window, cx);
                                });
                            }),
                        )
                    }),
            )
    }
}
