use super::{DESKTOP_SCROLLBAR_WIDTH, Library, Palette, Selection, WriteLane, desktop_scrollbar};
use chrono::{DateTime, Local};
use gpui::{
    App, Context, DragMoveEvent, EmptyView, Entity, EntityInputHandler, FontWeight, KeyBinding,
    KeyDownEvent, MouseButton, MouseDownEvent, Pixels, ScrollHandle, SharedString, Subscription,
    Window, actions, div, prelude::*, px, rgb, svg,
};
use gpui_component::{
    input::{EditorState, Input, InputEvent, InputState, Textarea, TextareaState},
    scroll::ScrollbarAxis,
};
use refract_native::comments::{Comment, CommentSelection, CommentUpdate, update_comments};
use std::{cell::Cell, collections::HashMap, rc::Rc};

const MIN_COMMENT_HEIGHT: Pixels = px(76.);

actions!(comment_draft, [NextControl, PreviousControl]);

pub(super) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", NextControl, Some("RefractCommentDraft > Input")),
        KeyBinding::new(
            "shift-tab",
            PreviousControl,
            Some("RefractCommentDraft > Input"),
        ),
    ]);
}

pub(super) struct CommentDrafts {
    search: Entity<InputState>,
    new_comment: Entity<TextareaState>,
    new_comment_size: Rc<CommentInputSize>,
    scroll: ScrollHandle,
    replies: HashMap<String, ReplyDraft>,
    _watch_search: Option<Subscription>,
}

struct ReplyDraft {
    input: Entity<TextareaState>,
    size: Rc<CommentInputSize>,
    expanded: bool,
}

struct CommentInputSize {
    height: Cell<Pixels>,
    resize_from: Cell<Option<(Pixels, Pixels)>>,
}

impl Default for CommentInputSize {
    fn default() -> Self {
        Self {
            height: Cell::new(MIN_COMMENT_HEIGHT),
            resize_from: Cell::new(None),
        }
    }
}

impl CommentDrafts {
    fn new(window: &mut Window, cx: &mut Context<Library>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search comments"));
        let new_comment = cx.new(|cx| TextareaState::new(window, cx).placeholder("Add a comment"));
        let mut drafts = Self {
            search,
            new_comment,
            new_comment_size: Rc::default(),
            scroll: ScrollHandle::new(),
            replies: HashMap::new(),
            _watch_search: None,
        };
        drafts.attach_search_watch(cx);
        drafts
    }

    /// Subscribe search changes to the owning `Library`. Re-attached
    /// to the new library when stashed drafts are restored into a
    /// reopened tab, so the watch never points at a closed library.
    fn attach_search_watch(&mut self, cx: &mut Context<Library>) {
        if self._watch_search.is_none() {
            let search = self.search.clone();
            self._watch_search = Some(cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
    }

    /// Drop the watch that notifies the owning `Library`, before the
    /// drafts are stashed away from a closing tab.
    fn detach_search_watch(&mut self) {
        self._watch_search = None;
    }
}

impl Library {
    pub(super) fn load_workspace_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        self.comment_drafts
            .entry(selection.project.id.clone())
            .or_insert_with(|| CommentDrafts::new(window, cx));
        self.load_comments(cx);
        cx.notify();
    }

    /// Remove a project's drafts, detaching the search watch from
    /// this library so a closed tab's callback cannot fire into it.
    /// The caller stashes the drafts for the session; nothing is
    /// written to disk.
    pub(super) fn take_comment_drafts(&mut self, project_id: &str) -> Option<CommentDrafts> {
        let mut drafts = self.comment_drafts.remove(project_id)?;
        drafts.detach_search_watch();
        Some(drafts)
    }

    /// Restore stashed drafts into a reopened tab's library,
    /// re-attaching the search watch to this library. Existing
    /// drafts win if this library somehow already has some.
    pub(super) fn restore_comment_drafts(
        &mut self,
        project_id: String,
        mut drafts: CommentDrafts,
        cx: &mut Context<Self>,
    ) {
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.comment_drafts.entry(project_id)
        {
            drafts.attach_search_watch(cx);
            entry.insert(drafts);
        }
    }

    fn toggle_reply(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drafts) = self
            .selection
            .as_ref()
            .and_then(|selection| self.comment_drafts.get_mut(&selection.project.id))
        else {
            return;
        };
        match drafts.replies.get_mut(id) {
            Some(reply) => reply.expanded = !reply.expanded,
            None => {
                let input =
                    cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a reply"));
                drafts.replies.insert(
                    id.to_owned(),
                    ReplyDraft {
                        input,
                        size: Rc::default(),
                        expanded: true,
                    },
                );
            }
        }
        cx.notify();
    }

    fn submit_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(file) = selection.file.clone() else {
            return;
        };
        let Some(drafts) = self.comment_drafts.get(&selection.project.id) else {
            return;
        };
        let input = drafts.new_comment.clone();
        let text = input.read(cx).value();
        if text.trim().is_empty() || self.busy(WriteLane::PROJECT_IDLE) {
            return;
        }
        let selected = selection
            .tabs
            .iter()
            .find(|tab| tab.path == file)
            .and_then(|tab| tab.editor.as_ref()?.as_ref().ok())
            .and_then(|document| {
                document
                    .state
                    .update(cx, |editor, cx| source_selection(editor, window, cx))
            });
        self.write_comment(
            CommentUpdate::Create {
                file: file.to_string(),
                text: text.to_string(),
                selection: selected,
            },
            Some((input, text)),
            window,
            cx,
        );
    }

    fn submit_reply(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reply) = self.selection.as_ref().and_then(|selection| {
            self.comment_drafts
                .get(&selection.project.id)?
                .replies
                .get(id)
        }) else {
            return;
        };
        let input = reply.input.clone();
        let text = input.read(cx).value();
        if text.trim().is_empty() {
            return;
        }
        self.write_comment(
            CommentUpdate::Reply {
                id: id.to_owned(),
                text: text.to_string(),
            },
            Some((input, text)),
            window,
            cx,
        );
    }

    fn write_comment(
        &mut self,
        update: CommentUpdate,
        draft: Option<(Entity<TextareaState>, SharedString)>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::PROJECT_IDLE) {
            return;
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        selection.comment_error = None;
        let submit_focus = window.focused(cx);
        self.comments_task = None;
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let save = cx
            .background_executor()
            .spawn(async move { update_comments(&path, &project, update) });
        self.comment_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = save.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.comment_write_task = None;
                if let Some(selection) = &mut library.selection {
                    match result {
                        Ok(comments) => {
                            selection.comments = Some(Ok(comments));
                            if let Some((input, submitted)) = draft
                                && input.read(cx).value() == submitted
                            {
                                let restore_focus = selection.tool
                                    == Some(crate::WorkspaceTool::Comments)
                                    && submit_focus
                                        .as_ref()
                                        .is_some_and(|focus| focus.is_focused(window));
                                input.update(cx, |state, cx| {
                                    state.set_value("", window, cx);
                                    if restore_focus {
                                        state.focus(window, cx);
                                    }
                                });
                            }
                        }
                        Err(error) => selection.comment_error = Some(error.to_string()),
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

    pub(super) fn comments_pane(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let panel = div()
            .id("comments-pane")
            .tab_index(3)
            .tab_stop(false)
            .tab_group()
            .size_full()
            .relative();
        let Some(drafts) = self.comment_drafts.get(&selection.project.id) else {
            return panel.child(div().p(px(24.)).child(crate::tool_heading("All Comments")));
        };
        let query = drafts.search.read(cx).value().to_lowercase();
        let ready = !self.busy(WriteLane::PROJECT_IDLE);
        let list = div().id("comment-list").w_full();
        let list = match &selection.comments {
            None => list.child("Loading comments…"),
            Some(Err(error)) => list.child(format!("Couldn’t load comments: {error}")),
            Some(Ok(comments)) => {
                let mut matches = comments
                    .iter()
                    .filter(|comment| {
                        query.is_empty()
                            || format!("{} {} {}", comment.text, comment.quote, comment.file)
                                .to_lowercase()
                                .contains(&query)
                    })
                    .peekable();
                if matches.peek().is_none() {
                    list.child(
                        div()
                            .p(px(24.))
                            .mt(px(16.))
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .rounded(px(8.))
                            .bg(rgb(palette.surface))
                            .child(if query.is_empty() {
                                "No comments yet. Add one to start a discussion."
                            } else {
                                "No comments match your search."
                            }),
                    )
                } else {
                    list.children(matches.map(|comment| {
                        comment_card(comment, drafts.replies.get(&comment.id), ready, palette, cx)
                    }))
                }
            }
        };
        let body = div()
            .w_full()
            .p(px(24.))
            .when(!cfg!(target_os = "macos"), |body| {
                body.pr(px(24.) + DESKTOP_SCROLLBAR_WIDTH)
            })
            .flex()
            .flex_col()
            .items_start()
            .child(div().mb(px(20.)).child(crate::tool_heading("All Comments")))
            .child(
                div()
                    .debug_selector(|| "comments-search".into())
                    .w(px(210.))
                    .max_w_full()
                    .child(
                        // Input's inherent height setter only applies to multiline inputs.
                        Styled::h(Input::new(&drafts.search), px(37.5))
                            .aria_label("Search comments")
                            .appearance(false)
                            .w_full()
                            .text_size(px(13.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(palette.form_border))
                            .bg(rgb(palette.surface)),
                    ),
            )
            .child(draft_input(
                &drafts.new_comment,
                &drafts.new_comment_size,
                "Add a comment",
                palette,
                cx,
            ))
            .child(
                comment_control(
                    "comment-submit",
                    "Comment",
                    ready && selection.file.is_some(),
                    palette,
                    cx,
                    |library, window, cx| library.submit_comment(window, cx),
                )
                .mt(px(13.))
                .h(px(40.))
                .px(px(17.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xffffff))
                .bg(rgb(palette.accent)),
            )
            .children(
                selection
                    .comment_error
                    .as_ref()
                    .map(|error| format!("Couldn’t update comments. {error}")),
            )
            .child(list);
        panel
            .child(
                div()
                    .id("comments-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&drafts.scroll)
                    .child(body),
            )
            .child(desktop_scrollbar(&drafts.scroll, palette).axis(ScrollbarAxis::Vertical))
    }
}

fn source_selection(
    editor: &mut EditorState,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> Option<CommentSelection> {
    let selection = editor.selected_text_range(false, window, cx)?.range;
    if selection.is_empty() {
        return None;
    }
    let prefix = editor.text_for_range(0..selection.start, &mut None, window, cx)?;
    let quote = editor.text_for_range(selection, &mut None, window, cx)?;
    let start = prefix.replace("\r\n", "\n").encode_utf16().count();
    let quote = quote.replace("\r\n", "\n").replace('\r', "\n");
    Some(CommentSelection {
        range: start..start + quote.encode_utf16().count(),
        quote,
    })
}

fn comment_card(
    comment: &Comment,
    reply: Option<&ReplyDraft>,
    ready: bool,
    palette: Palette,
    cx: &Context<Library>,
) -> impl IntoElement {
    let reference = if comment.quote.is_empty() {
        comment.file.clone()
    } else {
        format!("{}: {}", comment.file, comment.quote)
    };
    let open_id = comment.id.clone();
    let status_id = comment.id.clone();
    let reply_id = comment.id.clone();
    let resolve = !comment.resolved;
    let date = comment
        .created
        .as_deref()
        .and_then(|created| DateTime::parse_from_rfc3339(created).ok())
        .map(|date| {
            date.with_timezone(&Local)
                .format("%-m/%-d/%Y, %-I:%M:%S %p")
                .to_string()
        });
    let (status_surface, status_text) = match (comment.resolved, palette.canvas == 0x0a0a0a) {
        (false, _) => (palette.selection, palette.muted),
        (true, false) => (0xe4f2e9, 0x28674a),
        (true, true) => (0x28483a, 0xb7e9ca),
    };
    let expanded = reply.is_some_and(|reply| reply.expanded);
    let reply_toggle = comment_control(
        "reply-toggle",
        if expanded { "▾ Reply" } else { "▸ Reply" },
        true,
        palette,
        cx,
        move |library, window, cx| library.toggle_reply(&reply_id, window, cx),
    )
    .aria_label("Reply")
    .aria_expanded(expanded)
    .px_0()
    .py_0()
    .mt(px(2.));
    div()
        .id(SharedString::from(comment.id.clone()))
        .mt(px(16.))
        .p(px(16.))
        .border_1()
        .border_color(rgb(palette.border))
        .rounded(px(8.))
        .bg(rgb(palette.surface))
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .mb(px(10.))
                .text_size(px(12.))
                .text_color(rgb(palette.muted))
                .child(
                    div()
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(12.))
                        .bg(rgb(status_surface))
                        .text_color(rgb(status_text))
                        .child(if comment.resolved { "Resolved" } else { "Open" }),
                )
                .children(date),
        )
        .child(
            comment_control(
                "reference",
                reference,
                true,
                palette,
                cx,
                move |library, window, cx| library.open_comment(&open_id, window, cx),
            )
            .debug_selector(|| format!("comment-reference-{}", comment.id))
            .self_start()
            .max_w_full()
            .px_0()
            .py_0()
            .text_size(px(12.))
            .line_height(px(18.))
            .border_1()
            .border_color(gpui::transparent_black())
            .underline()
            .text_color(rgb(palette.focus)),
        )
        .when(comment.selection_unavailable(), |card| {
            card.child("Selection unavailable")
        })
        .child(div().my(px(10.)).child(comment.text.clone()))
        .when(!comment.replies.is_empty(), |card| {
            card.child(
                div()
                    .mt(px(12.))
                    .pl(px(12.))
                    .border_l(px(2.))
                    .border_color(rgb(palette.border))
                    .text_color(rgb(palette.muted))
                    .children(
                        comment
                            .replies
                            .iter()
                            .map(|reply| div().my(px(10.)).child(reply.text.clone())),
                    ),
            )
        })
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(6.))
                .when(comment.replies.is_empty(), |actions| actions.mt(px(2.)))
                .child(div().min_w(px(0.)).child(reply_toggle).when_some(
                    reply.filter(|reply| reply.expanded),
                    |form, reply| {
                        let comment_id = comment.id.clone();
                        form.flex_1()
                            .child(draft_input(
                                &reply.input,
                                &reply.size,
                                "Write a reply",
                                palette,
                                cx,
                            ))
                            .child(
                                comment_control(
                                    "reply-submit",
                                    "Reply",
                                    ready,
                                    palette,
                                    cx,
                                    move |library, window, cx| {
                                        library.submit_reply(&comment_id, window, cx)
                                    },
                                )
                                .text_size(px(12.)),
                            )
                    },
                ))
                .child(
                    comment_control(
                        "resolve",
                        if resolve { "Resolve" } else { "Reopen" },
                        ready,
                        palette,
                        cx,
                        move |library, window, cx| {
                            library.write_comment(
                                CommentUpdate::SetResolved {
                                    id: status_id.clone(),
                                    resolved: resolve,
                                },
                                None,
                                window,
                                cx,
                            )
                        },
                    )
                    .flex_none()
                    .text_size(px(12.))
                    .h(px(32.))
                    .px(px(9.))
                    .border_1()
                    .border_color(rgb(palette.input_border)),
                ),
        )
}

fn draft_input(
    input: &Entity<TextareaState>,
    size: &Rc<CommentInputSize>,
    label: &'static str,
    palette: Palette,
    cx: &Context<Library>,
) -> impl IntoElement {
    // Comment text areas use Tab to move focus.
    let start = size.clone();
    let moving = size.clone();
    let release = size.clone();
    let release_outside = size.clone();
    div()
        .relative()
        .w_full()
        .mt(px(12.))
        .key_context("RefractCommentDraft")
        .on_action(|_: &NextControl, window, cx| window.focus_next(cx))
        .on_action(|_: &PreviousControl, window, cx| window.focus_prev(cx))
        .child(
            Textarea::new(input)
                .aria_label(label)
                .h(size.height.get())
                .text_size(px(13.))
                .rounded(px(6.))
                .border_color(rgb(palette.form_border))
                .bg(rgb(palette.surface)),
        )
        .child(
            div()
                .id("comment-resize")
                .debug_selector(|| format!("comment-resize-{label}"))
                .absolute()
                .right(px(2.))
                .bottom(px(2.))
                .size(px(12.))
                .cursor_row_resize()
                .child(
                    svg()
                        .path("refract/resize-grip.svg")
                        .size_full()
                        .text_color(rgb(palette.muted)),
                )
                .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, _| {
                    start
                        .resize_from
                        .set(Some((event.position.y, start.height.get())));
                })
                .on_drag(size.clone(), |_, _, _, app| app.new(|_| EmptyView))
                .on_drag_move(cx.listener(
                    move |_, event: &DragMoveEvent<Rc<CommentInputSize>>, _, cx| {
                        if Rc::ptr_eq(event.drag(cx), &moving)
                            && let Some((y, height)) = moving.resize_from.get()
                        {
                            moving
                                .height
                                .set((height + event.event.position.y - y).max(MIN_COMMENT_HEIGHT));
                            cx.notify();
                        }
                    },
                ))
                .on_mouse_up(MouseButton::Left, move |_, _, _| {
                    release.resize_from.set(None)
                })
                .on_mouse_up_out(MouseButton::Left, move |_, _, _| {
                    release_outside.resize_from.set(None)
                }),
        )
}

fn comment_control(
    id: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    palette: Palette,
    cx: &Context<Library>,
    activate: impl Fn(&mut Library, &mut Window, &mut Context<Library>) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let by_key = activate.clone();
    let label = label.into();
    let hover = if id == "comment-submit" {
        palette.accent_hover
    } else {
        palette.selection
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .flex()
        .items_center()
        .px_2()
        .py_1()
        .rounded_md()
        .truncate()
        .child(label)
        .when(!enabled, |button| button.opacity(0.45))
        .when(enabled, |button| {
            button
                .tab_index(0)
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(hover)))
                .focus(move |style| style.bg(rgb(palette.selection)))
                .on_click(cx.listener(move |library, _, window, cx| activate(library, window, cx)))
                .on_key_down(
                    cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                            by_key(library, window, cx);
                        }
                    }),
                )
        })
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Modifiers, TestAppContext, point};
    use gpui_component::{Root, input::Position};
    use refract_native::list_projects;
    use std::fs;

    #[gpui::test]
    fn authors_a_comment_from_the_source_selection_and_updates_its_thread(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let projects = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = projects.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id":id,"name":"Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Result\n").unwrap();
        let project = list_projects(projects.path()).unwrap().pop().unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.path().to_path_buf(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| library.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let view = library.read(app);
            let editor = view.selection.as_ref().unwrap().tabs[0]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .clone();
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(Position::new(0, 0), window, cx)
            });
        });
        cx.simulate_keystrokes(
            "shift-right shift-right shift-right shift-right shift-right shift-right",
        );

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.select_workspace_tool(crate::WorkspaceTool::Comments, window, cx);
                view.comment_drafts[id].new_comment.update(cx, |input, cx| {
                    input.set_value("Clarify this result.", window, cx);
                    input.focus(window, cx);
                });
            });
        });
        cx.refresh().unwrap();
        let search_height = cx.debug_bounds("comments-search").unwrap().size.height;
        assert!((f32::from(search_height) - 37.5).abs() <= 0.5);
        let handle = cx
            .debug_bounds("comment-resize-Add a comment")
            .unwrap()
            .center();
        let destination = handle + point(px(0.), px(30.));
        cx.simulate_mouse_down(handle, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            handle + point(px(0.), px(12.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(destination, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(destination, MouseButton::Left, Modifiers::none());
        cx.update(|window, app| {
            let draft = &library.read(app).comment_drafts[id];
            assert!(draft.new_comment_size.height.get() > MIN_COMMENT_HEIGHT);
            draft
                .new_comment
                .clone()
                .update(app, |input, cx| input.focus(window, cx));
        });
        cx.simulate_keystrokes("tab enter");
        cx.run_until_parked();
        let comment_id = cx.update(|_, app| {
            let view = library.read(app);
            let comments = view
                .selection
                .as_ref()
                .unwrap()
                .comments
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap();
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0].text, "Clarify this result.");
            assert_eq!(comments[0].quote, "Result");
            assert!(
                view.comment_drafts[id]
                    .new_comment
                    .read(app)
                    .value()
                    .is_empty()
            );
            comments[0].id.clone()
        });
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.toggle_reply(&comment_id, window, cx);
                view.comment_drafts[id].replies[&comment_id]
                    .input
                    .update(cx, |input, cx| {
                        input.set_value("Added the assumptions.", window, cx);
                    });
                view.submit_reply(&comment_id, window, cx);
            });
        });
        cx.run_until_parked();
        for resolved in [true, false] {
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.write_comment(
                        CommentUpdate::SetResolved {
                            id: comment_id.clone(),
                            resolved,
                        },
                        None,
                        window,
                        cx,
                    );
                });
            });
            cx.run_until_parked();
            cx.update(|_, app| {
                let view = library.read(app);
                let comments = view
                    .selection
                    .as_ref()
                    .unwrap()
                    .comments
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap();
                assert_eq!(comments[0].resolved, resolved);
                assert_eq!(comments[0].replies[0].text, "Added the assumptions.");
            });
        }
    }

    #[gpui::test]
    fn drafts_survive_project_tab_close_and_reopen(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let projects = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = projects.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id":id,"name":"Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Result\n").unwrap();
        let project = list_projects(projects.path()).unwrap().pop().unwrap();

        cx.update(initialize_app);
        let mut tabs_entity = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                crate::project_tabs::ProjectTabs::new(projects.path().to_path_buf(), window, cx)
            });
            tabs_entity = Some(view.clone());
            Root::new(view, window, cx)
        });
        let tabs = tabs_entity.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| tabs.open_project(project, window, cx));
        });
        cx.run_until_parked();
        let first_view = cx.update(|_, app| {
            let tabs = tabs.read(app);
            assert_eq!(tabs.projects.len(), 1);
            tabs.projects[0].view.clone()
        });
        cx.update(|window, app| {
            first_view.update(app, |view, cx| {
                view.select_workspace_tool(crate::WorkspaceTool::Comments, window, cx);
                view.toggle_reply("comment-1", window, cx);
                let drafts = view.comment_drafts.get_mut(id).unwrap();
                drafts
                    .search
                    .update(cx, |input, cx| input.set_value("needle", window, cx));
                drafts.new_comment.update(cx, |input, cx| {
                    input.set_value("unsent comment", window, cx)
                });
                drafts.replies["comment-1"]
                    .input
                    .update(cx, |input, cx| input.set_value("unsent reply", window, cx));
            });
        });
        let (search_id, new_comment_id, reply_id) = cx.update(|_, app| {
            let drafts = &first_view.read(app).comment_drafts[id];
            (
                drafts.search.entity_id(),
                drafts.new_comment.entity_id(),
                drafts.replies["comment-1"].input.entity_id(),
            )
        });

        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| tabs.close_project(id, window, cx));
        });
        cx.run_until_parked();
        let stashed = cx.update(|_, app| {
            let tabs = tabs.read(app);
            assert!(tabs.projects.is_empty());
            let drafts = tabs
                .comment_drafts
                .get(id)
                .expect("drafts stashed on close");
            assert!(
                drafts._watch_search.is_none(),
                "closed library's watch detached"
            );
            (
                drafts.search.read(app).value().to_string(),
                drafts.new_comment.read(app).value().to_string(),
                drafts.replies["comment-1"]
                    .input
                    .read(app)
                    .value()
                    .to_string(),
            )
        });
        assert_eq!(
            stashed,
            (
                "needle".to_owned(),
                "unsent comment".to_owned(),
                "unsent reply".to_owned()
            )
        );

        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| tabs.reopen_closed_project_tab(window, cx));
        });
        cx.run_until_parked();
        let reopened = cx.update(|_, app| {
            let tabs = tabs.read(app);
            assert_eq!(tabs.projects.len(), 1);
            let reopened = tabs.projects[0].view.clone();
            assert_ne!(
                reopened.entity_id(),
                first_view.entity_id(),
                "reopen creates a new library view"
            );
            assert!(!tabs.comment_drafts.contains_key(id), "stash drained");
            reopened
        });
        cx.update(|window, app| {
            reopened.update(app, |view, cx| {
                view.select_workspace_tool(crate::WorkspaceTool::Comments, window, cx);
                let drafts = view.comment_drafts.get(id).expect("drafts restored");
                assert!(
                    drafts._watch_search.is_some(),
                    "watch re-attached to reopened library"
                );
                assert_eq!(drafts.search.entity_id(), search_id);
                assert_eq!(drafts.search.read(cx).value().as_str(), "needle");
                assert_eq!(drafts.new_comment.entity_id(), new_comment_id);
                assert_eq!(
                    drafts.new_comment.read(cx).value().as_str(),
                    "unsent comment"
                );
                let reply = &drafts.replies["comment-1"];
                assert!(reply.expanded);
                assert_eq!(reply.input.entity_id(), reply_id);
                assert_eq!(reply.input.read(cx).value().as_str(), "unsent reply");
            });
        });
    }
}
