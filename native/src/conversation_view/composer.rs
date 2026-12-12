use super::{
    AttachmentPreviews, ConversationPane, Library, Palette, Provider, RunningTurn, WriteLane,
    chat_button,
};
use gpui::{
    App, BoxShadow, ClipboardEntry, Context, Entity, EntityInputHandler, FocusHandle, Focusable,
    ImageFormat, KeyBinding, PathPromptOptions, SharedString, Subscription, Task,
    TestSupportExt as _, Window, div, point, prelude::*, px, rgb, rgba, svg,
};
use gpui_component::{
    Sizable, Size,
    input::{Enter, InputEvent, Paste, Textarea, TextareaState},
    tooltip::Tooltip,
};
use refract_native::conversation::{
    Attachment, ConversationDraft, MAX_ATTACHMENTS, attach_conversation_files,
    attach_conversation_image, save_conversation_draft,
};
use std::{collections::HashMap, time::Duration};

pub(super) struct Composer {
    pub(super) input: Entity<TextareaState>,
    pub(super) attachments: Vec<Attachment>,
    attachment_focus: HashMap<String, FocusHandle>,
    attach_focus: FocusHandle,
    focus_scope: FocusHandle,
    pub(super) dirty: bool,
    save_timer: Option<Task<()>>,
    _subscriptions: [Subscription; 5],
}

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "shift-enter",
        Enter {
            secondary: true,
            shift: true,
        },
        Some("RefractChat > Input"),
    )]);
}

impl Composer {
    pub(super) fn new(
        draft: ConversationDraft,
        window: &mut Window,
        cx: &mut Context<ConversationPane>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .placeholder("Ask anything…")
                .default_value(draft.text)
        });
        let events = cx.subscribe(&input, |pane, input, event: &InputEvent, cx| {
            let is_current = pane
                .composer
                .as_ref()
                .is_some_and(|composer| composer.input == input);
            if is_current && matches!(event, InputEvent::Change) {
                pane.schedule_draft_save(cx);
                cx.notify();
            }
        });
        let input_focus = input.read(cx).focus_handle(cx);
        let focus_scope = cx.focus_handle();
        let mut composer = Self {
            input,
            attachments: draft.attachments,
            attachment_focus: HashMap::new(),
            attach_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            focus_scope: focus_scope.clone(),
            dirty: false,
            save_timer: None,
            _subscriptions: [
                events,
                cx.on_focus(&input_focus, window, |_, _, cx| cx.notify()),
                cx.on_blur(&input_focus, window, |_, _, cx| cx.notify()),
                cx.on_focus_in(&focus_scope, window, |_, _, cx| cx.notify()),
                cx.on_focus_out(&focus_scope, window, |_, _, _, cx| cx.notify()),
            ],
        };
        composer.sync_attachment_focus(cx);
        composer
    }

    pub(super) fn sync_attachment_focus(&mut self, cx: &App) {
        self.attachment_focus
            .retain(|token, _| self.attachments.iter().any(|item| &item.token == token));
        for item in &self.attachments {
            self.attachment_focus
                .entry(item.token.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true).tab_index(1));
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub(super) fn draft(&self, provider: Option<Provider>, cx: &App) -> ConversationDraft {
        ConversationDraft {
            text: self.input.read(cx).value().to_string(),
            attachments: self.attachments.clone(),
            provider: provider.map(|provider| provider.as_str().into()),
        }
    }
}

impl ConversationPane {
    /// Debounced draft save. Runs on the pane entity: typing notifies
    /// only the pane, and the flush bridges to the Library (which owns
    /// the project paths and sidebar list refresh).
    pub(super) fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        let Some(composer) = &mut self.composer else {
            return;
        };
        composer.dirty = true;
        let delay = cx.background_executor().timer(Duration::from_millis(350));
        // The flush bridges straight to the owner: routing it through a
        // pane update would hold the pane lock while Library flush tries
        // to update the same pane.
        let owner = self.owner.clone();
        composer.save_timer = Some(cx.spawn(async move |_pane, cx| {
            delay.await;
            if let Some(owner) = owner {
                let _ = owner.update(cx, |library, cx| {
                    library.flush_chat_draft(cx);
                });
            }
        }));
    }
}

impl Library {
    pub(crate) fn flush_chat_draft(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(selection) = &self.selection else {
            return true;
        };
        let pane_entity = selection.conversation.clone();
        let draft = pane_entity.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return None;
            };
            composer.save_timer = None;
            if !composer.dirty {
                return None;
            }
            let mut draft = composer.draft(pane.provider, cx);
            if let Some(pending) = pane.running.as_ref().and_then(|turn| turn.pending.clone()) {
                pending.prepend_to(&mut draft);
            }
            Some(draft)
        });
        let Some(draft) = draft else {
            return true;
        };
        let active = pane_entity.read(cx).active.clone();
        match save_conversation_draft(&self.projects_dir, &selection.project, &active, &draft) {
            Ok(()) => {
                pane_entity.update(cx, |pane, _| {
                    if let Some(composer) = &mut pane.composer {
                        composer.dirty = false;
                    }
                });
                let (sidebar_open, list_busy) = {
                    let pane = pane_entity.read(cx);
                    (pane.sidebar_open, pane.list_task.is_some())
                };
                if sidebar_open {
                    let updated = !list_busy
                        && self
                            .projects_dir
                            .join(&selection.project.id)
                            .canonicalize()
                            .is_ok_and(|root| {
                                pane_entity
                                    .update(cx, |pane, cx| pane.update_draft_row(&root, &draft, cx))
                            });
                    if !updated {
                        self.refresh_conversation_list(cx);
                    }
                    cx.notify();
                }
                true
            }
            Err(error) => {
                pane_entity.update(cx, |pane, cx| {
                    pane.error = Some(format!("Couldn’t save chat draft. {error}"));
                    cx.notify();
                });
                cx.notify();
                false
            }
        }
    }

    fn attach_to_conversation(
        &mut self,
        screenshot: Option<Vec<u8>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::PROJECT_READY) || self.has_pending_navigation() {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(composer) = &pane.composer else {
            return;
        };
        let remaining = MAX_ATTACHMENTS.saturating_sub(composer.attachments.len());
        if remaining == 0 || pane.load_task.is_some() {
            return;
        }
        let id = pane.active.clone();
        let project = selection.project.clone();
        pane_entity.update(cx, |pane, _| pane.error = None);
        let sequence = self.project_open_sequence;
        let path = self.projects_dir.clone();
        let executor = cx.background_executor().clone();
        let picker = screenshot.is_none().then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Upload files & photos".into()),
            })
        });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = if let Some(image) = screenshot {
                executor
                    .spawn(async move {
                        attach_conversation_image(&path, &project, &image).map(|image| vec![image])
                    })
                    .await
                    .map_err(|error| error.to_string())
            } else {
                match picker
                    .expect("an attachment picker when no image was pasted")
                    .await
                {
                    Ok(Ok(Some(files))) => executor
                        .spawn(async move {
                            attach_conversation_files(&path, &project, &files, remaining)
                        })
                        .await
                        .map_err(|error| error.to_string()),
                    Ok(Err(error)) => Err(error.to_string()),
                    _ => Ok(Vec::new()),
                }
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if library.project_open_sequence == sequence
                    && let Some(selection) = &library.selection
                    && selection.conversation.read(cx).active == id
                {
                    let pane_entity = selection.conversation.clone();
                    let attached = match result {
                        Ok(files) if !files.is_empty() => pane_entity.update(cx, |pane, cx| {
                            if let Some(composer) = &mut pane.composer {
                                composer.attachments.extend(files);
                                composer.sync_attachment_focus(cx);
                                composer.dirty = true;
                                cx.notify();
                                true
                            } else {
                                false
                            }
                        }),
                        Ok(_) => false,
                        Err(error) => {
                            pane_entity.update(cx, |pane, cx| {
                                pane.error = Some(format!("Couldn’t attach files. {error}"));
                                cx.notify();
                            });
                            false
                        }
                    };
                    if attached {
                        library.flush_chat_draft(cx);
                    }
                }
                library.start_next_save(window, cx);
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn remove_draft_attachment(
        &mut self,
        token: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let token = token.to_owned();
        let removed = selection.conversation.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return false;
            };
            let Some(index) = composer
                .attachments
                .iter()
                .position(|item| item.token == token)
            else {
                return false;
            };
            composer.attachments.remove(index);
            if composer
                .attachment_focus
                .remove(&token)
                .is_some_and(|focus| focus.is_focused(window))
            {
                let next = index.min(composer.attachments.len().saturating_sub(1));
                let focus = composer
                    .attachments
                    .get(next)
                    .and_then(|item| composer.attachment_focus.get(&item.token))
                    .unwrap_or(&composer.attach_focus)
                    .clone();
                window.focus(&focus, cx);
            }
            composer.dirty = true;
            cx.notify();
            true
        });
        if !removed {
            return;
        }
        self.flush_chat_draft(cx);
        cx.notify();
    }
}

impl ConversationPane {
    // GPUI render helper: layout inputs come straight from the parent
    // render pass, so a parameter struct would add churn without reuse.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn composer_view(
        &self,
        composer: &Composer,
        previews: &AttachmentPreviews<'_>,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
        entry_write_busy: bool,
        idle_busy: bool,
    ) -> impl IntoElement {
        let remaining = composer.attachments.len() < MAX_ATTACHMENTS;
        let disabled = self.load_task.is_some() || entry_write_busy || !remaining;
        let can_send = !composer.input.read(cx).value().trim().is_empty();
        let permission_pending = self
            .running
            .as_ref()
            .and_then(RunningTurn::pending_permission)
            .is_some();
        let focus_within =
            composer.focus_scope.contains_focused(window, cx) || self.model_menu.is_some();
        let border = if focus_within {
            palette.accent
        } else {
            palette.sheet_rim
        };
        let editor_shown = self.editor_shown.get();
        let tooltip = if remaining {
            "Upload files & photos"
        } else {
            "Maximum of 10 attachments"
        };
        // Pending attachments stack inside the top of the capsule. While
        // a permission card is up they stay capped (and scrollable) so
        // the stop control always remains visible in short panes.
        let attachments_block = (!composer.attachments.is_empty()).then(|| {
            div()
                .id("chat-draft-fields")
                .flex_none()
                .flex()
                .flex_wrap()
                .gap_2()
                .px(px(12.))
                .pt(px(10.))
                .when(permission_pending, |block| {
                    block.max_h(px(36.)).overflow_y_scroll()
                })
                .children(composer.attachments.iter().map(|item| {
                    let token = item.token.clone();
                    let tooltip = format!("Remove {}", item.name);
                    div()
                        .id(SharedString::from(item.token.clone()))
                        .relative()
                        .flex_none()
                        .child(previews.render(item, palette, &cx.weak_entity()))
                        .child(
                            chat_button(
                                "remove-attachment",
                                palette,
                                cx,
                                move |pane, window, cx| {
                                    if let Some(owner) = pane.owner.clone() {
                                        let token = token.clone();
                                        window.defer(cx, move |window, app| {
                                            let _ = owner.update(app, |library, cx| {
                                                library.remove_draft_attachment(&token, window, cx)
                                            });
                                        });
                                    }
                                },
                            )
                            .track_focus(&composer.attachment_focus[&item.token])
                            .aria_label(tooltip.clone())
                            .absolute()
                            .top(px(-5.))
                            .right(px(-5.))
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .child(
                                svg()
                                    .path("refract/close.svg")
                                    .size(px(14.))
                                    .text_color(rgb(palette.muted)),
                            ),
                        )
                }))
        });
        let input_field = div()
            .id("chat-input")
            .flex_1()
            .min_w(px(0.))
            .debug_selector(|| "chat-input".into())
            .key_context("RefractChat")
            .capture_action({
                let input = composer.input.clone();
                cx.listener(move |pane, action: &Enter, window, cx| {
                    if input.update(cx, |input, cx| {
                        input.marked_text_range(window, cx).is_some()
                    }) {
                        cx.stop_propagation();
                        return;
                    }
                    if !action.secondary {
                        cx.stop_propagation();
                        if let Some(owner) = pane.owner.clone() {
                            window.defer(cx, move |window, app| {
                                let _ = owner.update(app, |library, cx| {
                                    library.send_assistant_turn(window, cx)
                                });
                            });
                        }
                    }
                })
            })
            .capture_action(cx.listener(|pane, _: &Paste, window, cx| {
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(ClipboardEntry::Image(image)) = item.entries().iter().find(
                        |entry| matches!(entry, ClipboardEntry::Image(image) if image.format == ImageFormat::Png)
                    )
                {
                    cx.stop_propagation();
                    if let Some(owner) = pane.owner.clone() {
                        let bytes = image.bytes.clone();
                        window.defer(cx, move |window, app| {
                            let _ = owner.update(app, |library, cx| {
                                library.attach_to_conversation(Some(bytes), window, cx)
                            });
                        });
                    }
                }
            }))
            .child(
                Textarea::new(&composer.input)
                    .aria_label("Ask anything")
                    .appearance(false)
                    .bordered(false)
                    .with_size(Size::XSmall)
                    .min_h(px(36.))
                    .max_h(px(if permission_pending { 36. } else { 120. }))
                    // The input's line box already leaves space above the first line.
                    .pb(px(8.))
                    .text_size(px(13.))
                    .line_height(gpui::relative(1.5)),
            );
        // Floating rim-lit capsule docked as a flex-none footer: the
        // message list and empty state always end cleanly above it. The
        // capsule is a single row first (paperclip, auto-growing text,
        // model picker + send/stop), centered to the 600px reading
        // column in expanded mode and full-width in split mode.
        div()
            .flex_none()
            .px(px(16.))
            .pt(px(6.))
            .pb(px(12.))
            .flex()
            .justify_center()
            .child(
                div()
                    .id("chat-composer")
                    .debug_selector(|| "chat-composer".into())
                    .test_support()
                    .track_focus(&composer.focus_scope)
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w_full()
                    .when(!editor_shown, |capsule| capsule.max_w(px(600.)))
                    .rounded(px(16.))
                    .border_1()
                    .border_color(rgb(border))
                    .bg(rgb(palette.capsule_bg))
                    .shadow(vec![BoxShadow {
                        inset: false,
                        color: rgba(palette.shadow).into(),
                        offset: point(px(0.), px(4.)),
                        blur_radius: px(16.),
                        spread_radius: px(0.),
                    }])
                    .children(attachments_block)
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(4.))
                            .child(
                                chat_button("attach", palette, cx, move |pane, window, cx| {
                                    if !disabled && let Some(owner) = pane.owner.clone() {
                                        window.defer(cx, move |window, app| {
                                            let _ = owner.update(app, |library, cx| {
                                                library.attach_to_conversation(None, window, cx)
                                            });
                                        });
                                    }
                                })
                                .track_focus(&composer.attach_focus)
                                .size(px(28.))
                                .flex_none()
                                .rounded_full()
                                .mb(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .tab_stop(!disabled)
                                .when(disabled, |button| button.cursor_default().opacity(0.5))
                                .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
                                .child(
                                    svg()
                                        .path("refract/attach.svg")
                                        .size(px(18.))
                                        .text_color(rgb(palette.muted)),
                                ),
                            )
                            .child(input_field)
                            .child(
                                div().flex_none().mb(px(4.)).child(
                                    self.assistant_controls(can_send, palette, cx, idle_busy),
                                ),
                            ),
                    ),
            )
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app};
    use gpui::{ClipboardItem, Image, Modifiers, TestAppContext};
    use gpui_component::WindowExt as _;
    use refract_native::{
        conversation::{ConversationId, load_conversation_draft},
        create_project,
    };
    use std::io::Cursor;

    #[gpui::test]
    fn pastes_and_removes_a_screenshot_without_losing_draft_text(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let input = cx.debug_bounds("chat-input").unwrap();
        assert_eq!(input.size.height, px(36.));
        cx.simulate_click(input.center(), Modifiers::none());
        cx.simulate_input("Continue the draft");
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::new(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let image = Image::from_bytes(ImageFormat::Png, bytes.into_inner());
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
        cx.update(|window, app| window.dispatch_action(Box::new(Paste), app));
        cx.run_until_parked();
        cx.refresh().unwrap();
        let id = ConversationId::default();
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.text, "Continue the draft");
        assert_eq!(draft.attachments[0].name, "Pasted screenshot.png");

        cx.run_until_parked();
        cx.refresh().unwrap();
        let thumbnail = cx.debug_bounds("preview-attachment").unwrap();
        assert_eq!(thumbnail.size, gpui::size(px(92.), px(66.)));
        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.refresh().unwrap();
        let viewport = cx.update(|window, _| window.viewport_size());
        let dialog = cx.debug_bounds("dialog-0").unwrap();
        assert!((dialog.size.width - viewport.width * 0.9).abs() <= px(1.));
        let full = cx.debug_bounds("chat-image-full").unwrap();
        assert_eq!(full.size, gpui::size(px(2.), px(2.)));
        let close = cx.debug_bounds("chat-image-close").unwrap();
        assert_eq!(close.size, gpui::size(px(40.), px(32.)));
        assert!((close.origin.y - dialog.origin.y - px(6.)).abs() <= px(1.));
        assert!((dialog.right() - close.right() - px(9.)).abs() <= px(1.));

        cx.simulate_click(full.center(), Modifiers::none());
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_click(dialog.center(), Modifiers::none());
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.update(|window, app| {
            let composer = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app)
                .composer
                .as_ref()
                .unwrap();
            let remove = composer.attachment_focus[&draft.attachments[0].token].clone();
            window.focus(&remove, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let composer = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app)
                .composer
                .as_ref()
                .unwrap();
            assert!(composer.attach_focus.is_focused(window));
        });
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.text, "Continue the draft");
        assert!(draft.attachments.is_empty());
    }
}
