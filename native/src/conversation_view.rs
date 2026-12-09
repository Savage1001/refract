use super::{
    Library, Palette, Selection, WriteLane, asset_image,
    vertically_lifted_card::{CardPosition, SlidingCard, VerticallyLiftedCard},
};
use gpui::{
    App, Bounds, BoxShadow, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, ObjectFit, Pixels, ScrollHandle, SharedString, StyledText,
    Subscription, Task, WeakEntity, Window, canvas, div, img, point, prelude::*, px, rgb, rgba,
    svg,
};
use gpui_component::{
    Icon, WindowExt,
    input::{Input, InputEvent, InputState, SelectAll},
    tooltip::Tooltip,
};
use refract_native::conversation::{
    Attachment, ChatSidebarAction, Conversation, ConversationDraft, ConversationId,
    ConversationSummary, Message, Provider, create_conversation, delete_conversation,
    list_conversations, load_conversation, load_conversation_draft, read_conversation_image,
    rename_conversation, update_chat_sidebar,
};
use refract_native::workspace_layout::Divider;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    io,
    rc::{Rc, Weak},
    time::Instant,
};

mod assistant;
mod composer;
mod markdown;
pub(crate) mod models;
mod thumbnails;
pub(super) mod titles;
use assistant::{InstalledProvider, RunningTurn, installed_providers};
use composer::Composer;
pub(super) use composer::init;
use thumbnails::{AttachmentPreviews, ConversationThumbnails};

const CHAT_SECTION_HEADER_HEIGHT: f32 = 22.;
const CHAT_CARD_ACTION_SIZE: f32 = 24.;
const CHAT_CARD_LOGO_SIZE: f32 = 16.;
const CHAT_CARD_TOP_INSET: f32 = 10.;

#[derive(Default)]
pub(super) struct ConversationPane {
    pub(super) sidebar_open: bool,
    active: ConversationId,
    history: Option<Conversation>,
    rows: Option<io::Result<Vec<ConversationRow>>>,
    chat_list_scroll: ScrollHandle,
    chat_card_positions: RefCell<HashMap<ConversationId, Rc<Cell<Option<CardPosition>>>>>,
    chat_drop_origin: Option<(ConversationId, Pixels)>,
    chat_section_motion: Cell<Option<ChatSectionMotion>>,
    chat_grab_y: Rc<Cell<Pixels>>,
    chat_lift: Weak<ChatLift>,
    load_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    title_jobs: HashMap<ConversationId, titles::TitleJob>,
    image_task: Option<Task<()>>,
    thumbnails: ConversationThumbnails,
    scroll: ScrollHandle,
    /// Pending scroll anchor to the latest prompt: `(message index,
    /// applied once)`. The anchor stays set through one stable frame
    /// after its first application, because assistant replies now parse
    /// in the background — the first prepaint can measure heights from
    /// still-empty reply parts, and the anchor must re-apply once the
    /// landed parse grows them.
    prompt_anchor: Rc<Cell<Option<(usize, bool)>>>,
    /// Assistant reply parses currently in flight for this conversation
    /// (see `markdown::assistant_reply`); the prompt anchor waits for
    /// them to land so it measures final reply heights. Replaced
    /// whenever a conversation is shown.
    reply_parses: Rc<Cell<usize>>,
    arriving_message: Cell<Option<(usize, Instant)>>,
    /// `SharedString` conversions of assistant reply texts, keyed by message
    /// index, so rendering an unchanged reply does not allocate a fresh
    /// string copy every frame. Cleared whenever a conversation is shown.
    reply_sources: RefCell<HashMap<usize, CachedReplySource>>,
    welcome_dismissed: bool,
    draft: Option<NameDraft>,
    composer: Option<Composer>,
    providers: Vec<InstalledProvider>,
    providers_loaded: bool,
    provider: Option<Provider>,
    model_menu: Option<Entity<models::ModelMenu>>,
    model_anchor: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    model_trigger: Option<FocusHandle>,
    models: HashMap<Provider, Entity<models::ModelPicker>>,
    running: Option<RunningTurn>,
    announcement: Option<&'static str>,
    error: Option<String>,
    /// The Library that owns this pane through `Selection`. Read for
    /// slow-changing workspace state and bridged to for discrete
    /// cross-pane actions; streaming progress, composer edits, and
    /// thumbnail loads notify only this entity.
    owner: Option<WeakEntity<Library>>,
    /// Layout props set by the parent Library render each frame (it owns
    /// the pane-slide timeline and divider geometry): whether the editor
    /// is shown beside the chat, whether the pane is mid-slide, and the
    /// messages opacity for the current slide.
    pub(super) editor_shown: Cell<bool>,
    pub(super) animated: Cell<bool>,
    pub(super) messages_opacity: Cell<Option<f32>>,
    /// Library write-lane state for the composer controls, set by the
    /// parent render alongside the slide props (a Library-only write
    /// start/finish must bust the cached pane or the composer enables
    /// stale).
    pub(super) entry_write_busy: Cell<bool>,
    pub(super) idle_busy: Cell<bool>,
    /// Renders of this pane; lets tests prove pane-local notifications.
    pub(super) render_count: usize,
    /// Global theme changes bust the cached subtree (palette colors are
    /// read at render time and are not part of the cache key).
    _theme_subscription: Option<Subscription>,
}

impl ConversationPane {
    pub(super) fn new(owner: WeakEntity<Library>, cx: &mut Context<Self>) -> Self {
        let theme_subscription =
            cx.observe_global::<gpui_component::Theme>(|_view, cx| cx.notify());
        Self {
            owner: Some(owner),
            _theme_subscription: Some(theme_subscription),
            ..Self::default()
        }
    }

    pub(super) fn owner_project_sequence(&self, cx: &App) -> u64 {
        self.owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| library.project_open_sequence)
                    .ok()
            })
            .unwrap_or(0)
    }

    /// The chat-divider handle, built here because it overlays this
    /// pane's root; drag state itself lives on the Library and the
    /// listeners bridge to it (discrete drags, not streaming churn).
    fn chat_resize_handle(
        &self,
        palette: Palette,
        height: f32,
        highlighted: bool,
        focus: &FocusHandle,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("chat-resize")
            .debug_selector(|| "chat-resize".to_owned())
            .tab_index(4)
            .track_focus(focus)
            .flex_none()
            .absolute()
            .top(px(-5.))
            .left(gpui::relative(0.25))
            .right(gpui::relative(0.25))
            .h(px(18.))
            .cursor_row_resize()
            .group("chat-resize")
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(gpui::relative(0.5))
                    .ml(px(-23.))
                    .w(px(46.))
                    .h(px(2.))
                    .rounded(px(2.))
                    .bg(rgb(if highlighted {
                        palette.focus
                    } else {
                        palette.input_border
                    }))
                    .group_hover("chat-resize", move |style| style.bg(rgb(palette.focus))),
            )
            .tooltip(|window, cx| Tooltip::new("Resize chat").build(window, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                    if let Some(owner) = view.owner.clone() {
                        let _ = owner.update(cx, |library, cx| {
                            library.begin_divider_drag(Divider::Chat, event.position.y, height, cx)
                        });
                    }
                }),
            )
            .on_drag(crate::workspace_layout_view::DividerGhost, |_, _, _, cx| {
                cx.new(|_| crate::workspace_layout_view::DividerGhost)
            })
            .on_drag_move(cx.listener(
                move |view,
                      event: &gpui::DragMoveEvent<crate::workspace_layout_view::DividerGhost>,
                      window,
                      cx| {
                    if let Some(owner) = view.owner.clone() {
                        let _ = owner.update(cx, |library, cx| {
                            library.drag_divider_to(
                                Divider::Chat,
                                event.event.position.y,
                                window,
                                cx,
                            )
                        });
                    }
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if let Some(owner) = view.owner.clone() {
                        let _ = owner.update(cx, |library, cx| library.end_divider_drag(cx));
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if let Some(owner) = view.owner.clone() {
                        let _ = owner.update(cx, |library, cx| library.end_divider_drag(cx));
                    }
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                let delta = match event.keystroke.key.as_str() {
                    "down" => -10.,
                    "up" => 10.,
                    _ => return,
                };
                if let Some(owner) = view.owner.clone() {
                    let _ = owner.update(cx, |library, cx| {
                        library.nudge_divider(Divider::Chat, delta, height, window, cx)
                    });
                }
                cx.stop_propagation();
            }))
    }
}

/// One cached reply text conversion. `identity` is `(buffer address, len,
/// content hash)` of the source `String`: validity is rechecked on every
/// render, so a same-length edit or a reused allocation still misses.
struct CachedReplySource {
    identity: (usize, usize, u64),
    source: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatSection {
    Pinned,
    Recent,
}

impl ChatSection {
    const ALL: [Self; 2] = [Self::Pinned, Self::Recent];

    fn of(row: &ConversationRow) -> Self {
        if row.summary.pin_order.is_some() {
            Self::Pinned
        } else {
            Self::Recent
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pinned => "Pinned",
            Self::Recent => "Recent",
        }
    }

    fn rows(self, rows: &[ConversationRow]) -> impl Iterator<Item = &ConversationRow> {
        rows.iter()
            .filter(move |row| row.summary.draft_preview.is_none() && Self::of(row) == self)
    }
}

#[derive(Clone, Copy)]
struct ChatSectionMotion {
    visible: bool,
    from: f32,
    start: Instant,
}

impl ChatSectionMotion {
    fn progress(self, now: Instant) -> f32 {
        let target = if self.visible { 1. } else { 0. };
        let progress = super::workspace_motion::layout_progress(self.start, now).unwrap_or(1.);
        self.from + (target - self.from) * progress
    }
}

struct ChatListLayout {
    headers: [Cell<Bounds<Pixels>>; 2],
    rows: [Vec<(ConversationId, Cell<Bounds<Pixels>>)>; 2],
    drafts: Vec<ConversationId>,
}

impl ChatListLayout {
    fn matches(&self, rows: &[ConversationRow]) -> bool {
        rows.iter()
            .filter(|row| row.summary.draft_preview.is_some())
            .map(|row| &row.summary.id)
            .eq(&self.drafts)
            && ChatSection::ALL.into_iter().all(|section| {
                section
                    .rows(rows)
                    .map(|row| &row.summary.id)
                    .eq(self.rows[section as usize].iter().map(|(id, _)| id))
            })
    }
}

#[derive(Clone)]
struct ChatDrag {
    project_sequence: u64,
    layout: Rc<ChatListLayout>,
    section: ChatSection,
    index: usize,
}

impl ChatDrag {
    fn id(&self) -> &ConversationId {
        &self.layout.rows[self.section as usize][self.index].0
    }
}

enum ChatCardMode {
    Plain,
    Draggable(ChatDrag),
    Lifted { action: Option<ChatSection> },
}

struct ChatLift {
    drag: ChatDrag,
    grab_y: Pixels,
    height: Pixels,
    scroll_y: Pixels,
    section: Cell<ChatSection>,
    gap: Cell<Option<ChatGap>>,
    gap_position: Rc<Cell<Option<CardPosition>>>,
}

#[derive(Clone, Copy)]
struct ChatGap {
    landing: (ChatSection, usize),
    bounds: Bounds<Pixels>,
    scroll_y: Pixels,
}

impl ChatLift {
    fn landing(&self, window: &Window, scroll: &ScrollHandle) -> Option<(ChatSection, usize)> {
        let pointer = window.mouse_position();
        if !scroll.bounds().contains(&pointer) {
            self.gap.set(None);
            return None;
        }
        let layout = &self.drag.layout;
        let unpinned_only = layout.rows[ChatSection::Pinned as usize].is_empty();
        if let Some(gap) = self.gap.get()
            && !(unpinned_only && gap.landing.0 == ChatSection::Pinned)
        {
            let y = pointer.y - (scroll.offset().y - gap.scroll_y);
            if y >= gap.bounds.top() && y < gap.bounds.bottom() {
                return Some(gap.landing);
            }
            self.gap.set(None);
        }

        // Use the original geometry so moving the preview gap never moves its own target.
        let y = pointer.y - (scroll.offset().y - self.scroll_y);
        if y < layout.headers[ChatSection::Pinned as usize].get().top() - px(8.) {
            return None;
        }
        let extent = self.height + px(8.);
        let boundary_shift = match (self.drag.section, self.section.get()) {
            (ChatSection::Recent, ChatSection::Pinned) if !unpinned_only => extent,
            (ChatSection::Pinned, ChatSection::Recent) => -extent,
            _ => px(0.),
        };
        let recent_top = if unpinned_only {
            // Reserve the full heading height even before the empty section is revealed.
            layout.headers[ChatSection::Pinned as usize].get().top()
                + px(CHAT_SECTION_HEADER_HEIGHT)
        } else {
            // The divider moves with the gap. Keep the full visible end slot droppable.
            layout.headers[ChatSection::Recent as usize].get().top()
        };
        let section = if y < recent_top + boundary_shift {
            ChatSection::Pinned
        } else {
            ChatSection::Recent
        };
        self.section.set(section);
        let y = if section == ChatSection::Recent && self.drag.section == ChatSection::Pinned {
            y + extent
        } else {
            y
        };
        let index = layout.rows[section as usize]
            .iter()
            .filter(|(id, _)| id != self.drag.id())
            .take_while(|(_, bounds)| y >= bounds.get().center().y)
            .count();
        Some((section, index))
    }
}

struct ChatDragView {
    _lift: Option<Rc<ChatLift>>,
}

impl gpui::Render for ChatDragView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

struct ConversationRow {
    summary: ConversationSummary,
    rename_focus: FocusHandle,
}

struct NameDraft {
    id: ConversationId,
    title: String,
    input: gpui::Entity<InputState>,
    rename_focus: FocusHandle,
    _events: Subscription,
}

enum Change {
    Create,
    Rename {
        id: ConversationId,
        title: String,
    },
    Generated {
        id: ConversationId,
        title: titles::GeneratedTitle,
        automatic: bool,
    },
}

impl ConversationPane {
    /// Display a chat, returning whether the selected provider changed.
    /// Callers run inside a `Library` update (where re-updating the owner
    /// would panic), so they invalidate the warm process themselves.
    fn display(
        &mut self,
        id: ConversationId,
        history: Conversation,
        draft: io::Result<ConversationDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.active = id;
        self.announcement = None;
        self.image_task = None;
        self.clear_thumbnails(window);
        let draft = draft.unwrap_or_else(|error| {
            self.error = Some(format!("Couldn’t load chat draft. {error}"));
            ConversationDraft::default()
        });
        let saved = history
            .provider
            .as_deref()
            .and_then(|name| Provider::parse(name).ok());
        let provider = draft
            .provider
            .as_deref()
            .and_then(|name| Provider::parse(name).ok())
            .or(saved)
            .or_else(|| self.providers.first().map(InstalledProvider::kind));
        // Opening a chat can change the selected provider (saved draft or
        // history); a warm process belongs to the previous provider.
        let provider_changed = provider != self.provider;
        self.provider = provider;
        self.model_menu = None;
        self.model_trigger = Some(cx.focus_handle().tab_stop(true));
        self.show_history(history);
        self.composer = Some(Composer::new(draft, window, cx));
        provider_changed
    }

    pub(super) fn clear_thumbnails(&mut self, window: &mut Window) {
        self.thumbnails.clear(window);
    }

    fn selected_provider(&self) -> Option<&InstalledProvider> {
        let kind = self.provider?;
        self.providers
            .iter()
            .find(|provider| provider.kind() == kind)
    }

    /// Returns the cached `SharedString` for the assistant reply at `index`
    /// when its source text is unchanged, allocating a conversion only on
    /// the first render (or after the text at that index changes).
    fn reply_source(&self, index: usize, text: &str) -> SharedString {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let identity = (text.as_ptr() as usize, text.len(), hasher.finish());
        let mut cache = self.reply_sources.borrow_mut();
        if let Some(cached) = cache.get(&index)
            && cached.identity == identity
        {
            return cached.source.clone();
        }
        let source = SharedString::from(text);
        cache.insert(
            index,
            CachedReplySource {
                identity,
                source: source.clone(),
            },
        );
        source
    }

    fn show_history(&mut self, history: Conversation) {
        self.reply_sources.borrow_mut().clear();
        self.reply_parses = Rc::new(Cell::new(0));
        self.arriving_message.set(None);
        self.scroll = ScrollHandle::new();
        self.prompt_anchor = Rc::new(Cell::new(
            history
                .messages
                .iter()
                .rposition(|message| matches!(message, Message::User { .. }))
                .map(|index| (index, false)),
        ));
        if self.prompt_anchor.get().is_none() {
            self.scroll.scroll_to_bottom();
        }
        self.history = Some(history);
    }

    fn update_draft_row(
        &mut self,
        root: &std::path::Path,
        draft: &ConversationDraft,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(history), Some(Ok(rows))) = (&self.history, &mut self.rows) else {
            return false;
        };
        let summary = history.draft_summary(self.active.clone(), root, draft);
        let previous = rows.iter().position(|row| row.summary.id == self.active);
        if let Some(summary) = summary {
            if let Some(index) = previous {
                rows[index].summary = summary;
            } else {
                rows.push(ConversationRow {
                    summary,
                    rename_focus: cx.focus_handle().tab_stop(true).tab_index(1),
                });
            }
            rows.sort_by_key(|row| row.summary.sidebar_sort_key());
        } else if let Some(index) = previous {
            rows.remove(index);
        }
        true
    }

    fn seed_chat_drop(&self, id: ConversationId, top: Pixels, now: Instant) {
        self.chat_card_positions
            .borrow_mut()
            .entry(id)
            .or_default()
            .set(Some(CardPosition {
                target: top,
                from: top,
                start: now,
            }));
    }

    fn set_rows(&mut self, result: io::Result<Vec<ConversationSummary>>, cx: &mut Context<Self>) {
        let mut previous: HashMap<_, _> = self
            .rows
            .take()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.summary.id, row.rename_focus))
            .collect();
        self.rows = Some(result.map(|rows| {
            rows.into_iter()
                .map(|summary| {
                    let rename_focus = previous
                        .remove(&summary.id)
                        .unwrap_or_else(|| cx.focus_handle().tab_stop(true).tab_index(1));
                    ConversationRow {
                        summary,
                        rename_focus,
                    }
                })
                .collect()
        }));
    }
}

fn image_preview_close(focus: &FocusHandle, palette: Palette) -> impl IntoElement {
    div()
        .id("chat-image-close")
        .debug_selector(|| "chat-image-close".into())
        .role(gpui::Role::Button)
        .aria_label("Close image preview")
        .track_focus(focus)
        .absolute()
        .top(px(5.))
        .right(px(8.))
        .w(px(40.))
        .h(px(32.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(palette.hover)))
        .focus_visible(move |style| {
            style.shadow(vec![
                BoxShadow {
                    color: rgb(palette.accent).into(),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(4.),
                    inset: false,
                },
                BoxShadow {
                    color: rgb(palette.surface).into(),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(2.),
                    inset: false,
                },
            ])
        })
        .on_click(|_, window, app| window.close_dialog(app))
        .child(
            svg()
                .path("refract/close.svg")
                .size(px(18.))
                .text_color(rgb(palette.text)),
        )
}

impl Library {
    fn preview_conversation_image(
        &mut self,
        image: Attachment,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let sequence = self.project_open_sequence;
        let token = image.token.clone();
        let load = cx.background_executor().spawn(async move {
            let (kind, bytes) = read_conversation_image(&path, &project, &token)?;
            asset_image::decode(bytes, kind)
        });
        let pane_for_task = pane_entity.clone();
        let image_task = cx.spawn_in(window, async move |library, cx| {
            let result = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                if library.project_open_sequence != sequence {
                    return;
                }
                if library.selection.is_none() {
                    return;
                }
                pane_for_task.update(cx, |pane, _| pane.image_task = None);
                match result {
                    Ok(bitmap) => {
                        let close_focus = cx.focus_handle().tab_stop(true);
                        let button_focus = close_focus.clone();
                        window.open_dialog(cx, move |dialog, window, app| {
                            let viewport = window.viewport_size();
                            let palette = Palette::for_theme(app);
                            let dimensions = bitmap.size(0);
                            let image_width = dimensions.width.0 as f32;
                            let image_height = dimensions.height.0 as f32;
                            let dialog_width = viewport.width * 0.9;
                            let max_width = (viewport.width * 0.85)
                                .min(dialog_width - px(26.))
                                .max(px(1.));
                            let max_height = (viewport.height * 0.78)
                                .min(viewport.height * 0.9 - px(54.))
                                .max(px(1.));
                            let scale = (f32::from(max_width) / image_width)
                                .min(f32::from(max_height) / image_height)
                                .min(1.);
                            let width = px(image_width * scale);
                            let height = px(image_height * scale);
                            let release = bitmap.clone();
                            dialog
                                .centered()
                                .width(dialog_width)
                                .min_h(px(0.))
                                .p_0()
                                .rounded(px(12.))
                                .bg(rgb(palette.surface))
                                .border_color(rgb(palette.input_border))
                                .close_button(false)
                                .child(
                                    div()
                                        .id("chat-image-content")
                                        .role(gpui::Role::Group)
                                        .aria_label("Image preview")
                                        .relative()
                                        .px(px(12.))
                                        .pt(px(40.))
                                        .pb(px(12.))
                                        .child(
                                            div()
                                                .id("chat-image-padding")
                                                .absolute()
                                                .inset_0()
                                                .on_click(|_, window, app| {
                                                    window.close_dialog(app)
                                                }),
                                        )
                                        .child(
                                            div().w(width).h(height).occlude().child(
                                                img(bitmap.clone())
                                                    .id("chat-image-full")
                                                    .debug_selector(|| "chat-image-full".into())
                                                    .role(gpui::Role::Image)
                                                    .aria_label(image.name.clone())
                                                    .size_full()
                                                    .object_fit(ObjectFit::Contain),
                                            ),
                                        )
                                        .child(image_preview_close(&button_focus, palette)),
                                )
                                .on_close(move |_, window, _| {
                                    let _ = window.drop_image(release.clone());
                                })
                        });
                        window.focus(&close_focus, cx);
                    }
                    Err(error) => {
                        pane_for_task.update(cx, |pane, cx| {
                            pane.error = Some(format!("Couldn’t preview {}. {error}", image.name));
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            });
        });
        pane_entity.update(cx, |pane, _| pane.image_task = Some(image_task));
    }

    pub(super) fn load_project_conversation(
        &mut self,
        id: ConversationId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.load_chat(id, false, window, cx);
    }

    fn load_chat(
        &mut self,
        id: ConversationId,
        remember_open: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_chat_draft(cx);
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let sequence = self.project_open_sequence;
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        pane_entity.update(cx, |pane, _| pane.error = None);
        let needs_providers = !pane_entity.read(cx).providers_loaded;
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let account = self.settings.account.service();
        let profile = self.profile.clone();
        let load = cx.background_executor().spawn(async move {
            let history = load_conversation(&path, &project, &id);
            let draft = load_conversation_draft(&path, &project, &id);
            let providers = needs_providers.then(|| {
                let profile = profile.dir();
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                let providers = installed_providers(profile, account);
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                let providers = installed_providers(profile);
                providers
            });
            (id, history, draft, providers)
        });
        let load_task = cx.spawn_in(window, async move |library, cx| {
            let (id, result, draft, providers) = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                if library.project_open_sequence == sequence {
                    library.flush_chat_draft(cx);
                }
                if library.project_open_sequence == sequence
                    && let Some(selection) = &library.selection
                {
                    let pane_entity = selection.conversation.clone();
                    let (opened, provider_changed) = pane_entity.update(cx, |pane, cx| {
                        pane.load_task = None;
                        if let Some(providers) = providers {
                            pane.providers = providers;
                            pane.providers_loaded = true;
                        }
                        cx.notify();
                        match result {
                            Ok(history) => {
                                let changed = pane.display(id.clone(), history, draft, window, cx);
                                (true, changed)
                            }
                            Err(error) => {
                                pane.error = Some(format!("Couldn’t open chat. {error}"));
                                (false, false)
                            }
                        }
                    });
                    if provider_changed {
                        library.invalidate_warm_process();
                    }
                    if opened {
                        if remember_open {
                            library.change_chat_sidebar(&id, ChatSidebarAction::Open, cx);
                        }
                        if cfg!(not(all(test, feature = "ui-tests"))) {
                            library.prepare_model_picker(window, cx);
                        }
                    }
                    cx.notify();
                }
            });
        });
        pane_entity.update(cx, |pane, _| pane.load_task = Some(load_task));
        cx.notify();
    }

    fn refresh_conversation_list(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let sequence = self.project_open_sequence;
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let list = cx
            .background_executor()
            .spawn(async move { list_conversations(&path, &project) });
        let task = cx.spawn(async move |library, cx| {
            let result = list.await;
            let _ = library.update(cx, |library, cx| {
                if library.project_open_sequence == sequence
                    && let Some(selection) = &library.selection
                {
                    selection.conversation.update(cx, |pane, cx| {
                        pane.list_task = None;
                        pane.set_rows(result, cx);
                        if let Some((id, top)) = pane.chat_drop_origin.take() {
                            pane.seed_chat_drop(id, top, cx.background_executor().now());
                        }
                    });
                    cx.notify();
                }
            });
        });
        pane_entity.update(cx, |pane, _| pane.list_task = Some(task));
    }

    fn switch_project_sidebar(&mut self, chats: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            let pane_entity = selection.conversation.clone();
            if pane_entity.read(cx).sidebar_open != chats {
                selection.sidebar_disclosure.settle();
                selection.sidebar_fade.restart(window, cx);
                pane_entity.update(cx, |pane, _| pane.sidebar_open = chats);
            }
            if chats {
                selection.file_search.suspend();
                self.refresh_conversation_list(cx);
            } else {
                self.refresh_file_search(window, cx);
                self.refresh_file_thumbnails(window, cx);
            }
            cx.notify();
        }
    }

    fn change_conversation(&mut self, change: Change, window: &Window, cx: &mut Context<Self>) {
        let writable = !self.busy(WriteLane::PROJECT_READY) && !self.has_pending_navigation();
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        if !writable {
            pane_entity.update(cx, |pane, cx| {
                pane.error = Some("Wait for the current project operation to finish.".into());
                cx.notify();
            });
            cx.notify();
            return;
        }
        let creating = matches!(change, Change::Create);
        if creating && pane_entity.read(cx).load_task.is_some() {
            return;
        }
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let sequence = self.project_open_sequence;
        let renamed = pane_entity.update(cx, |pane, _| {
            pane.error = None;
            pane.list_task = None;
            match &change {
                Change::Rename { id, title } => {
                    pane.title_jobs.remove(id);
                    Some((id.clone(), title.trim().to_string()))
                }
                Change::Generated { id, title, .. } => Some((id.clone(), title.title.clone())),
                Change::Create => None,
            }
        });
        let automatic = matches!(
            change,
            Change::Generated {
                automatic: true,
                ..
            }
        );
        let regenerating = matches!(change, Change::Generated { .. });
        let operation = cx.background_executor().spawn(async move {
            match change {
                Change::Create => create_conversation(&path, &project).map(Some),
                Change::Rename { id, title } => {
                    rename_conversation(&path, &project, &id, &title).map(|()| Some(id))
                }
                Change::Generated { id, title, .. } => {
                    titles::save(&path, &project, &id, &title).map(|saved| saved.then_some(id))
                }
            }
        });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if creating && library.project_open_sequence == sequence {
                    library.flush_chat_draft(cx);
                }
                if library.project_open_sequence == sequence
                    && let Some(selection) = &library.selection
                {
                    let pane_entity = selection.conversation.clone();
                    match result {
                        Ok(id) => {
                            if let Some((target, title)) = renamed {
                                if id.is_some() {
                                    pane_entity.update(cx, |pane, cx| {
                                        if pane.active == target
                                            && let Some(history) = &mut pane.history
                                        {
                                            history.title = Some(title);
                                        }
                                        cx.notify();
                                    });
                                }
                            } else if let Some(id) = id {
                                let provider_changed = pane_entity.update(cx, |pane, cx| {
                                    let changed = pane.display(
                                        id,
                                        Conversation::default(),
                                        Ok(ConversationDraft::default()),
                                        window,
                                        cx,
                                    );
                                    cx.notify();
                                    changed
                                });
                                if provider_changed {
                                    library.invalidate_warm_process();
                                }
                            }
                            if pane_entity.read(cx).sidebar_open {
                                library.refresh_conversation_list(cx);
                            }
                            if creating && cfg!(not(all(test, feature = "ui-tests"))) {
                                library.prepare_model_picker(window, cx);
                            }
                        }
                        Err(error) if !automatic => {
                            let verb = if creating {
                                "create"
                            } else if regenerating {
                                "regenerate the title for"
                            } else {
                                "rename"
                            };
                            pane_entity.update(cx, |pane, cx| {
                                pane.error = Some(format!("Couldn’t {verb} chat. {error}"));
                                cx.notify();
                            });
                        }
                        Err(_) => {}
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

    fn edit_conversation_name(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(row) = pane
            .rows
            .as_ref()
            .and_then(|rows| rows.as_ref().ok())
            .and_then(|rows| rows.iter().find(|row| row.summary.id == id))
        else {
            return;
        };
        let title = row.summary.title.clone();
        let rename_focus = row.rename_focus.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title.clone()));
        let events = cx.subscribe_in(&input, window, |library, input, event, window, cx| {
            if !library
                .selection
                .as_ref()
                .and_then(|s| s.conversation.read(cx).draft.as_ref())
                .is_some_and(|draft| draft.input == *input)
            {
                return;
            }
            match event {
                InputEvent::PressEnter { .. } => {
                    library.finish_conversation_name(true, true, window, cx)
                }
                InputEvent::Blur => library.finish_conversation_name(true, false, window, cx),
                _ => {}
            }
        });
        pane_entity.update(cx, |pane, _| {
            pane.draft = Some(NameDraft {
                id,
                title,
                input: input.clone(),
                rename_focus,
                _events: events,
            });
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let focus = input.read(cx).focus_handle(cx);
        window.defer(cx, move |window, app| {
            if focus.is_focused(window) {
                window.draw(app).clear(app);
                focus.dispatch_action(&SelectAll, window, app);
            }
        });
        cx.notify();
    }

    fn finish_conversation_name(
        &mut self,
        save: bool,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(draft) = selection
            .conversation
            .update(cx, |pane, _| pane.draft.take())
        else {
            return;
        };
        if restore_focus {
            window.focus(&draft.rename_focus, cx);
        }
        let value = draft.input.read(cx).value();
        let title = value.trim();
        if save && !title.is_empty() && title != draft.title {
            self.change_conversation(
                Change::Rename {
                    id: draft.id,
                    title: title.into(),
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn project_sidebar_tabs(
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

    fn change_chat_sidebar(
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

    pub(super) fn conversation_list(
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
                    if !cx.has_active_drag() && library.entry_write_task.is_none() {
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

    pub(super) fn docked_agent_height(
        &self,
        pane: &ConversationPane,
        window: &Window,
        _cx: &App,
    ) -> f32 {
        let pending = pane.running.as_ref().and_then(RunningTurn::pending_message);
        let has_messages = pending.is_some()
            || pane.history.as_ref().is_some_and(|chat| {
                chat.messages.iter().any(|message| {
                    matches!(
                        message,
                        Message::User { .. } | Message::Assistant { .. } | Message::Error { .. }
                    )
                })
            });
        let viewport = window.viewport_size();
        self.workspace_layout.chat_height(
            f32::from(viewport.width),
            f32::from(viewport.height),
            has_messages,
        )
    }
}

impl Render for ConversationPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;
        let palette = Palette::for_theme(cx);
        let editor_shown = self.editor_shown.get();
        let animated = self.animated.get();
        let messages_opacity = self.messages_opacity.get();
        // The docked height depends on this pane's own messages, so it is
        // computed from `self` here rather than read back through the
        // Library (which would re-read this entity while it renders).
        let has_messages = self
            .running
            .as_ref()
            .and_then(RunningTurn::pending_message)
            .is_some()
            || self.history.as_ref().is_some_and(|chat| {
                chat.messages.iter().any(|message| {
                    matches!(
                        message,
                        Message::User { .. } | Message::Assistant { .. } | Message::Error { .. }
                    )
                })
            });
        let (height, messages_focus, chat_highlighted, chat_focus) = self
            .owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| {
                        let selection = library.selection.as_ref();
                        let viewport = window.viewport_size();
                        let height = selection
                            .map(|_| {
                                library.workspace_layout.chat_height(
                                    f32::from(viewport.width),
                                    f32::from(viewport.height),
                                    has_messages,
                                )
                            })
                            .unwrap_or(0.);
                        let messages_focus = selection.map(|selection| {
                            selection.workspace_motion.chat_messages_focus.clone()
                        });
                        let chat_focus = library.chat_resize_focus.clone();
                        (
                            height,
                            messages_focus,
                            library.chat_divider_highlighted(window),
                            chat_focus,
                        )
                    })
                    .ok()
            })
            .unwrap_or((0., None, false, cx.focus_handle()));
        let entry_write_busy = self.entry_write_busy.get();
        let idle_busy = self.idle_busy.get();
        let pending = self.running.as_ref().and_then(RunningTurn::pending_message);
        let viewport = window.viewport_size();
        let (width, viewport_height) = (f32::from(viewport.width), f32::from(viewport.height));
        let short = viewport_height <= 720.;
        let margin = if width <= 800. { 10. } else { 16. };
        let padding = if width <= 800. { 10. } else { 12. };
        let header = div()
            .h(px(30.))
            .mb(px(if short { 4. } else { 8. }))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Conversation"),
            )
            .child(
                chat_button("expand-chat", palette, cx, move |view, window, cx| {
                    if let Some(owner) = view.owner.clone() {
                        window.defer(cx, move |window, app| {
                            let _ = owner.update(app, |library, cx| {
                                library.expand_workspace_chat(editor_shown, window, cx)
                            });
                        });
                    }
                })
                .aria_label(if editor_shown {
                    "Expand chat"
                } else {
                    "Show editor"
                })
                .px_2()
                .py_1()
                .child(if editor_shown {
                    "Expand chat"
                } else {
                    "Show editor"
                }),
            )
            .child(
                chat_button("new-chat", palette, cx, |view, window, cx| {
                    if let Some(owner) = view.owner.clone() {
                        window.defer(cx, move |window, app| {
                            let _ = owner.update(app, |library, cx| {
                                library.change_conversation(Change::Create, window, cx)
                            });
                        });
                    }
                })
                .aria_label("New chat")
                .size(px(26.))
                .text_size(px(19.))
                .flex()
                .items_center()
                .justify_center()
                .tooltip(|window, cx| Tooltip::new("New chat").build(window, cx))
                .child("+"),
            );
        let scroll = self.scroll.clone();
        let prompt_anchor = self.prompt_anchor.clone();
        let reply_parses = self.reply_parses.clone();
        let previews = AttachmentPreviews::new(&self.thumbnails);
        let arrival = self.arriving_message.get().and_then(|(index, start)| {
            if !cx.reduce_motion()
                && window.is_visible()
                && !(window.last_input_was_keyboard()
                    && messages_focus
                        .as_ref()
                        .is_some_and(|focus| focus.contains_focused(window, cx)))
                && let Some(progress) =
                    super::workspace_motion::layout_progress(start, cx.background_executor().now())
            {
                window.request_animation_frame();
                return Some((index, progress));
            }
            self.arriving_message.set(None);
            None
        });
        let render_message = |index, message: &Message| {
            message_content(index, message, &previews, self, palette, cx).when_some(
                arrival.filter(|(target, _)| *target == index),
                |block, (_, progress)| {
                    block
                        .opacity(progress)
                        .when(matches!(message, Message::User { .. }), |block| {
                            block.relative().top(px(5. * (1. - progress)))
                        })
                },
            )
        };
        let history = div()
            .on_children_prepainted(move |_, window, cx| {
                let viewport = scroll.bounds();
                if viewport.size.height <= px(0.) {
                    return;
                }
                if let Some((index, applied)) = prompt_anchor.get()
                    && reply_parses.get() == 0
                    && let Some(prompt) = scroll.bounds_for_item(index)
                {
                    let mut offset = scroll.offset();
                    // GPUI populates the scroll viewport during prepaint. Use the
                    // measured bounds to keep the same gap above the latest prompt.
                    let y = (viewport.top() + px(12.) - prompt.top())
                        .clamp(-scroll.max_offset().y, px(0.));
                    // The counter gate above waited out in-flight reply
                    // parses, so heights are final — but the scroll range
                    // still reflects the last painted frame, so keep the
                    // anchor through the first application: only a frame
                    // that finds the prompt already at the anchored
                    // offset (range and heights stable) releases it.
                    prompt_anchor.set(Some((index, true)));
                    if offset.y != y {
                        offset.y = y;
                        scroll.set_offset(offset);
                        window.defer(cx, |window, _| window.refresh());
                    } else if applied {
                        prompt_anchor.set(None);
                    } else {
                        window.defer(cx, |window, _| window.refresh());
                    }
                }
            })
            .id("chat-messages")
            .when_some(messages_focus.clone(), |messages, focus| {
                messages.track_focus(&focus)
            })
            .when_some(messages_opacity, |messages, opacity| {
                messages.opacity(opacity)
            })
            .role(gpui::Role::Group)
            .aria_label("Conversation messages")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .px_1()
            .pt(px(2.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        let history = match &self.history {
            None if self.error.is_none() => history.child("Loading conversation…"),
            None => history,
            Some(history_data) if history_data.messages.is_empty() && pending.is_none() => history
                .when(!self.welcome_dismissed, |history| {
                    history
                        .child(
                            div()
                                .text_size(px(13.))
                                .line_height(px(19.5))
                                .font_weight(FontWeight::BOLD)
                                .child("Welcome to Refract!"),
                        )
                        .child(
                            div()
                                .mt_1()
                                .pr_6()
                                .text_size(px(12.))
                                .line_height(px(19.2))
                                .text_color(rgb(palette.muted))
                                .child("Ask about your LaTeX, research, or writing."),
                        )
                        .child(
                            chat_button("dismiss-welcome", palette, cx, |view, window, cx| {
                                view.welcome_dismissed = true;
                                if let Some(composer) = &view.composer {
                                    composer.focus(window, cx);
                                }
                                cx.notify();
                            })
                            .aria_label("Dismiss welcome")
                            .absolute()
                            .top_0()
                            .right_0()
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(|window, cx| Tooltip::new("Dismiss welcome").build(window, cx))
                            .child(
                                svg()
                                    .path("refract/close.svg")
                                    .size(px(18.))
                                    .text_color(rgb(palette.muted)),
                            ),
                        )
                }),
            Some(conversation) => history
                .children(
                    conversation
                        .messages
                        .iter()
                        .enumerate()
                        .map(|(index, message)| render_message(index, message)),
                )
                .children(pending.map(|message| {
                    render_message(conversation.messages.len(), &message)
                        .debug_selector(|| "pending-assistant-prompt".into())
                })),
        };
        // As a cached view the pane is laid out at the style size without
        // parent flex stretch, so the card sits in a full-size wrapper:
        // the wrapper fills the column and the card's own margins apply
        // inside it (w_full + mx on the card itself would overflow the
        // bounds by the margins and shift the composer row right).
        div().w_full().h_full().flex().flex_col().child(
            previews
                .observe(div(), self, cx)
                .id("conversation")
                .debug_selector(|| "conversation".into())
                .relative()
                .flex()
                .flex_col()
                .mx(px(margin))
                .mb(px(margin))
                .p(px(padding))
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(palette.surface))
                .shadow(vec![BoxShadow {
                    inset: false,
                    color: rgba(palette.shadow).into(),
                    offset: point(px(0.), px(4.)),
                    blur_radius: px(16.),
                    spread_radius: px(0.),
                }])
                .when(editor_shown && !animated, |panel| {
                    panel.h(px(height)).flex_none()
                })
                .when(animated, |panel| panel.flex_1().min_h(px(0.)))
                .when(!editor_shown && !animated, |pane| {
                    pane.flex_1().min_h(px(0.)).mt(px(margin))
                })
                .child(header)
                .children(
                    self.error
                        .clone()
                        .map(|error| div().text_color(rgb(palette.warning)).child(error)),
                )
                .child(
                    history
                        .child(self.assistant_status(palette))
                        .child(div().h(px(16.)).flex_none()),
                )
                .children(self.assistant_permission(palette, cx))
                .children(self.composer.as_ref().map(|composer| {
                    self.composer_view(
                        composer,
                        &previews,
                        palette,
                        window,
                        cx,
                        entry_write_busy,
                        idle_busy,
                    )
                }))
                .when(editor_shown && !animated, |panel| {
                    panel.child(self.chat_resize_handle(
                        palette,
                        height,
                        chat_highlighted,
                        &chat_focus,
                        cx,
                    ))
                }),
        )
    }
}

fn chat_drop_gap(
    lift: Rc<ChatLift>,
    landing: (ChatSection, usize),
    scroll: &ScrollHandle,
    palette: Palette,
    animate: bool,
) -> impl IntoElement {
    let scroll = scroll.clone();
    let gap_scroll = scroll.clone();
    let position = lift.gap_position.clone();
    SlidingCard {
        card: div()
            .debug_selector(|| "chat-drop-gap".into())
            .relative()
            .h(lift.height)
            .mb(px(8.))
            .rounded(px(12.))
            .border_1()
            .border_color(rgb(palette.accent).opacity(0.55))
            .bg(rgb(palette.accent).opacity(0.09))
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(10.))
                    .w(px(24.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(rgb(palette.accent)),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        lift.gap.set(Some(ChatGap {
                            landing,
                            bounds,
                            scroll_y: gap_scroll.offset().y,
                        }));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element(),
        position,
        held_top: None,
        scroll,
        animate,
    }
}

fn chat_card_title(title: String, palette: Palette, shimmer: Option<Instant>) -> impl IntoElement {
    let title_row = div()
        .truncate()
        .text_color(rgb(palette.text))
        .font_weight(FontWeight::SEMIBOLD);
    let Some(started_at) = shimmer else {
        return title_row.child(title);
    };

    let title = StyledText::new(title);
    let layout = title.layout().clone();
    title_row
        .relative()
        .child(div().opacity(0.).child(title))
        .child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    let progress = (started_at.elapsed().as_secs_f32() / 2.2).fract();
                    let radius = 36.;
                    let muted = rgb(palette.muted);
                    let bright = rgb(palette.text);
                    let line_height = layout.line_height();

                    // Repaint the already truncated and shaped text in visual order.
                    let mut origin = layout.bounds().origin;
                    for line in layout.line_layouts() {
                        let center = progress * (f32::from(line.width()) + 2. * radius) - radius;
                        let line = &line.unwrapped_layout;
                        let baseline =
                            origin + point(px(0.), (line_height + line.ascent - line.descent) / 2.);
                        for run in &line.runs {
                            for glyph in &run.glyphs {
                                let position = baseline + glyph.position;
                                if glyph.is_emoji {
                                    let _ = window.paint_emoji(
                                        position,
                                        run.font_id,
                                        glyph.id,
                                        line.font_size,
                                    );
                                } else {
                                    let distance = (f32::from(glyph.position.x) - center).abs();
                                    let strength = (1. - distance / radius).max(0.);
                                    let color = muted.blend(bright.alpha(strength));
                                    let _ = window.paint_glyph(
                                        position,
                                        run.font_id,
                                        glyph.id,
                                        line.font_size,
                                        color.into(),
                                    );
                                }
                            }
                        }
                        origin.y += line_height;
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
}

fn chat_timestamp(modified: std::time::SystemTime, now: chrono::DateTime<chrono::Local>) -> String {
    let modified = chrono::DateTime::<chrono::Local>::from(modified);
    let elapsed = now.signed_duration_since(modified);
    match elapsed.num_minutes() {
        ..=0 => "Now".into(),
        minutes if minutes < 60 => format!("{minutes} min ago"),
        _ if modified.date_naive() == now.date_naive() => {
            format!("{} hr ago", elapsed.num_hours())
        }
        _ if now.date_naive().pred_opt() == Some(modified.date_naive()) => "Yesterday".into(),
        _ => modified.format("%b %-d, %Y").to_string(),
    }
}

fn chat_button<T: 'static>(
    id: &'static str,
    palette: Palette,
    cx: &Context<T>,
    callback: impl Fn(&mut T, &mut Window, &mut Context<T>) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    chat_button_base(id, palette, cx, callback).hover(move |style| style.bg(rgb(palette.selection)))
}

fn chat_button_base<T: 'static>(
    id: &'static str,
    palette: Palette,
    cx: &Context<T>,
    callback: impl Fn(&mut T, &mut Window, &mut Context<T>) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let keyboard = callback.clone();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .debug_selector(move || id.into())
        .tab_index(1)
        .rounded_md()
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(rgb(palette.muted))
        .focus(move |style| style.text_color(rgb(palette.focus)))
        .on_click(cx.listener(move |view, event, window, cx| {
            if matches!(
                event,
                gpui::ClickEvent::Mouse(_) | gpui::ClickEvent::Touch(_)
            ) {
                callback(view, window, cx);
            }
        }))
        .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                keyboard(view, window, cx);
            }
        }))
}

fn message_content(
    index: usize,
    message: &Message,
    previews: &AttachmentPreviews<'_>,
    pane: &ConversationPane,
    palette: Palette,
    cx: &Context<ConversationPane>,
) -> gpui::Stateful<gpui::Div> {
    let block = div()
        .id(index)
        .my_2()
        .rounded(px(8.))
        .py(px(10.))
        .text_size(px(13.))
        .line_height(px(21.45));
    match message {
        Message::User { text, attachments } => {
            block
                .role(gpui::Role::Group)
                .aria_label("You")
                .ml_6()
                .px_3()
                .bg(rgb(palette.message))
                .child(gpui::text!(id = "prompt-text", text.clone()))
                .children(
                    attachments
                        .as_ref()
                        .filter(|files| !files.is_empty())
                        .map(|files| {
                            div().mt_2().flex().flex_wrap().gap_2().children(
                                files.iter().map(|file| previews.render(file, palette, cx)),
                            )
                        }),
                )
        }
        Message::Assistant { text } => block.pr_3().child(markdown::assistant_reply(
            index,
            pane.active.as_str().into(),
            pane.reply_parses.clone(),
            pane.reply_source(index, text),
            palette,
        )),
        Message::Error { text } => block
            .px_3()
            .bg(rgb(palette.error_surface))
            .text_color(rgb(palette.error))
            .child(text.clone()),
        Message::Handoff { from, to, status } => {
            let caption = match status.as_str() {
                "pending" => "Context handoff pending",
                "failed" => "Context handoff failed",
                _ => "Context handoff",
            };
            block
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.))
                .text_color(rgb(palette.muted))
                .child(caption)
                .child(format!("{} → {}", provider_name(from), provider_name(to)))
                .child(div().h(px(1.)).flex_1().bg(rgb(palette.border)))
        }
        Message::Unsupported => block.hidden(),
    }
}

fn provider_name(provider: &str) -> &str {
    match provider {
        "codex" => "Codex",
        "opencode" => "OpenCode",
        _ => provider,
    }
}

#[cfg(test)]
mod reply_source_tests {
    use super::*;

    #[test]
    fn unchanged_reply_reuses_the_cached_shared_string_and_edits_recache() {
        let pane = ConversationPane::default();
        let mut text = "An assistant reply with enough text to heap-allocate.".to_string();
        let first = pane.reply_source(3, &text);
        let second = pane.reply_source(3, &text);
        // Same underlying buffer: no allocation or copy on the second call.
        assert!(std::ptr::eq(first.as_str(), second.as_str()));

        // Equal content in a different allocation is a different source
        // string, so it converts (and caches) afresh.
        let other = text.clone();
        let third = pane.reply_source(3, &other);
        assert_eq!(third, first);
        assert!(!std::ptr::eq(third.as_str(), first.as_str()));

        // An in-place edit keeps the buffer address and length but changes
        // the hash, so the cache must not serve the stale conversion.
        text.replace_range(..1, "X");
        let fourth = pane.reply_source(3, &text);
        assert!(fourth.starts_with('X'));
        assert!(!std::ptr::eq(fourth.as_str(), third.as_str()));
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app, workspace_motion::LAYOUT_DURATION};
    use gpui::{Modifiers, TestAppContext};
    use refract_native::create_project;

    #[gpui::test]
    fn reopening_a_chat_keeps_its_unavailable_provider_and_blocks_sending(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let history_path = projects.join(&project.id).join(".refract-chat.json");
        let history = |provider: &str| {
            serde_json::to_vec(&serde_json::json!({
                "provider": provider,
                "sessionId": "example",
                "messages": [{"role": "user", "text": "Previous message"}]
            }))
            .unwrap()
        };
        std::fs::write(&history_path, history("opencode")).unwrap();
        let id = ConversationId::default();
        let save_draft = |provider: Option<&str>| {
            refract_native::conversation::save_conversation_draft(
                &projects,
                &project,
                &id,
                &ConversationDraft {
                    text: "New message".into(),
                    provider: provider.map(str::to_owned),
                    ..Default::default()
                },
            )
            .unwrap();
        };
        save_draft(None);

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            })
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                let codex = InstalledProvider::CodexAccount(view.settings.account.service());
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                let codex = InstalledProvider::CodexAccount;
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                pane_entity.update(cx, |pane, _| {
                    pane.providers = vec![codex];
                    pane.providers_loaded = true;
                });
            });
        });

        // The saved provider and a draft's explicit override can each be unavailable.
        for (saved, draft) in [("opencode", None), ("codex", Some("opencode"))] {
            let contents = history(saved);
            std::fs::write(&history_path, &contents).unwrap();
            save_draft(draft);
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.load_project_conversation(id.clone(), window, cx)
                })
            });
            cx.run_until_parked();
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.send_assistant_turn(window, cx);
                    let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                    assert_eq!(pane.provider, Some(Provider::OpenCode));
                    assert!(pane.selected_provider().is_none());
                    assert!(pane.running.is_none());
                    assert_eq!(
                        pane.composer.as_ref().unwrap().input.read(cx).value(),
                        "New message"
                    );
                });
            });
            assert_eq!(std::fs::read(&history_path).unwrap(), contents);
        }
    }

    #[gpui::test]
    fn opens_existing_chats_and_creates_and_renames_a_conversation(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let existing = ConversationId::parse("ed02e1d3-c2c1-4bb2-94aa-966d9275ed14").unwrap();
        let project_dir = projects.join(&project.id);
        std::fs::create_dir(project_dir.join(".refract-chats")).unwrap();
        std::fs::write(
            project_dir.join(".refract-chat.json"),
            include_bytes!("../../test/fixtures/parity-conversation.json"),
        )
        .unwrap();
        let reply = format!(
            "It states $x^2$ as the main result.\n\n$$x^2$$\n\n> $$y^2$$\n\n{}",
            "Details from the methodology section.\n\n".repeat(24),
        );
        std::fs::write(
            project_dir
                .join(".refract-chats")
                .join(format!("{}.json", existing.as_str())),
            serde_json::to_vec(&serde_json::json!({
                "sessionId": "example",
                "provider": "codex",
                "messages": [
                    {"role": "user", "text": "Review the introduction."},
                    {"role": "assistant", "text": "The introduction is clear."},
                    {"role": "user", "text": "Check the abstract."},
                    {"role": "assistant", "text": reply}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            assert_eq!(chat.active, ConversationId::default());
            assert!(chat.scroll.max_offset().y > px(0.));
            assert_eq!(chat.scroll.offset().y, px(0.));
        });

        let tabs = cx.debug_bounds("chats-tab").unwrap().center();
        let files_tab = cx.debug_bounds("files-tab").unwrap().center();
        cx.simulate_click(tabs, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("tree/main.tex").is_none());
        let sidebar_opacity = |_: &mut Window, app: &mut gpui::App| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .sidebar_fade
                .current_opacity(app)
        };
        assert_eq!(cx.update(sidebar_opacity), Some(0.8));
        cx.executor().advance_clock(LAYOUT_DURATION / 4);
        cx.update(|window, app| window.simulate_next_frame(app));
        let before_reversal = cx.update(sidebar_opacity).unwrap();
        assert!(before_reversal > 0.8 && before_reversal < 1.0);
        cx.simulate_click(files_tab, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.update(sidebar_opacity), Some(before_reversal));
        assert!(cx.debug_bounds("tree/main.tex").is_some());
        assert!(cx.debug_bounds("active-chat-actions").is_none());
        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.simulate_click(files_tab, Modifiers::none());
        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        assert_eq!(cx.update(sidebar_opacity), None);

        cx.simulate_click(tabs, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-section/Pinned").is_none());
        assert!(cx.debug_bounds("chat-section/Recent").is_none());
        let row = cx
            .debug_bounds("open-chat/ed02e1d3-c2c1-4bb2-94aa-966d9275ed14")
            .unwrap()
            .center();
        cx.simulate_click(row, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            assert_eq!(chat.active, existing);
            assert_eq!(chat.history.as_ref().unwrap().messages.len(), 4);
            let viewport = chat.scroll.bounds();
            let prompt = chat.scroll.bounds_for_item(2).unwrap();
            let last_message = chat.scroll.bounds_for_item(3).unwrap();
            assert!(
                viewport.bottom() - (last_message.bottom() - chat.scroll.max_offset().y) >= px(16.)
            );
            assert_eq!(
                prompt.top() + chat.scroll.offset().y - viewport.top(),
                px(12.)
            );
        });
        let actions = cx.debug_bounds("active-chat-actions").unwrap();
        cx.simulate_mouse_move(actions.center(), gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let logo = cx.debug_bounds("active-chat-logo").unwrap();
        let actions = cx.debug_bounds("active-chat-actions").unwrap();
        assert_eq!(logo.size, gpui::size(px(16.), px(16.)));
        assert_eq!(actions.size, gpui::size(px(24.), px(24.)));
        assert_eq!(logo.center().y, actions.center().y);
        assert_eq!(cx.update(sidebar_opacity), Some(0.8));
        cx.update(|window, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            let focus = chat
                .rows
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .find(|row| row.summary.id == existing)
                .unwrap()
                .rename_focus
                .clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert_eq!(cx.update(sidebar_opacity), None);

        let inline = cx.debug_bounds("assistant-inline-math").unwrap();
        let line = cx.debug_bounds("assistant-math-line").unwrap();
        assert!(line.size.height <= px(27.), "{line:?}, formula {inline:?}");
        assert!(
            inline.left() > line.left() + px(35.),
            "{line:?}, formula {inline:?}"
        );
        let start = point(inline.left() + px(1.), inline.center().y);
        let end = point(inline.right() - px(1.), inline.center().y);
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });
        cx.update(|_, app| {
            assert_eq!(
                app.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("$x^2$")
            );
        });
        let formula = cx.debug_bounds("assistant-formula-1").unwrap();
        assert!(formula.size.height > px(0.));
        let quote = cx.debug_bounds("assistant-math-quote").unwrap();
        let quoted_formula = cx.debug_bounds("assistant-formula-0").unwrap();
        assert!(quote.contains(&quoted_formula.center()));
        let create = cx.debug_bounds("new-chat").unwrap().center();
        cx.simulate_click(create, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        let created = cx.update(|_, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            assert_eq!(chat.rows.as_ref().unwrap().as_ref().unwrap().len(), 2);
            assert_ne!(chat.active, existing);
            assert_ne!(chat.active, ConversationId::default());
            chat.active.clone()
        });
        cx.update(|window, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            let input = &chat.composer.as_ref().unwrap().input;
            window.focus(&input.read(app).focus_handle(app), app);
        });
        cx.simulate_input("Unsent prompt");
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                assert!(view.flush_chat_draft(cx));
            })
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-section/Drafts").is_some());
        let rename = cx.debug_bounds("active-chat-actions").unwrap().center();
        cx.simulate_click(rename, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            list_conversations(&projects, &project).unwrap()[0].pin_order,
            Some(0)
        );

        let neighbor = create_conversation(&projects, &project).unwrap();
        rename_conversation(&projects, &project, &neighbor, "Pinned neighbor").unwrap();
        update_chat_sidebar(&projects, &project, &neighbor, ChatSidebarAction::PinFirst).unwrap();
        cx.update(|_, app| library.update(app, |view, cx| view.refresh_conversation_list(cx)));
        cx.run_until_parked();
        cx.refresh().unwrap();

        cx.executor().advance_clock(LAYOUT_DURATION / 4);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let heading = cx.debug_bounds("chat-section/Pinned").unwrap();
        assert!(heading.size.height > px(0.) && heading.size.height < px(22.));
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("chat-section/Pinned").unwrap().size.height,
            px(22.)
        );
        assert!(cx.debug_bounds("chat-section/Recent").is_some());

        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();

        let row_selector = "open-chat/ed02e1d3-c2c1-4bb2-94aa-966d9275ed14";
        let original = cx.debug_bounds(row_selector).unwrap();
        let source = original.center();
        let target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            source + gpui::point(px(0.), px(-8.)),
            gpui::MouseButton::Left,
            Modifiers::none(),
        );
        let target = target + point(px(24.), px(0.));
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let expected_cursor = if cfg!(windows) {
            gpui::CursorStyle::PointingHand
        } else {
            gpui::CursorStyle::OpenHand
        };
        assert_eq!(
            cx.update(|_, app| app.active_drag_cursor_style()),
            Some(expected_cursor),
        );
        let lifted = cx.debug_bounds(row_selector).unwrap();
        assert_eq!(lifted.left(), original.left());
        assert_eq!(lifted.size, original.size);
        assert_eq!(lifted.center().y, target.y);
        let gap = cx.debug_bounds("chat-drop-gap").unwrap();
        let target = point(gap.center().x, gap.bottom() - px(4.));
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("chat-drop-gap").unwrap(), gap);
        let unpainted = cx.debug_bounds("chat-section/Recent").unwrap().center();
        cx.simulate_mouse_up(unpainted, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            list_conversations(&projects, &project).unwrap()[0].id,
            existing
        );
        assert!(cx.debug_bounds("chat-drop-gap").is_none());

        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();

        let source = cx.debug_bounds(row_selector).unwrap().center();
        let pinned_target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
        let recent_target = cx.debug_bounds("chat-section/Recent").unwrap().center();
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(pinned_target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let pinned_gap = cx.debug_bounds("chat-drop-gap").unwrap();
        cx.simulate_mouse_move(recent_target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("chat-drop-gap").unwrap(), pinned_gap);
        cx.executor().advance_clock(LAYOUT_DURATION / 4);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let moving_gap = cx.debug_bounds("chat-drop-gap").unwrap();
        assert!(moving_gap.top() > pinned_gap.top());
        let release = point(moving_gap.center().x, moving_gap.top() + px(4.));
        cx.simulate_mouse_move(release, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(release, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            list_conversations(&projects, &project)
                .unwrap()
                .iter()
                .find(|row| row.id == existing)
                .unwrap()
                .pin_order,
            None
        );

        let released = cx.debug_bounds(row_selector).unwrap().top();
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert_ne!(cx.debug_bounds(row_selector).unwrap().top(), released);
        let source = cx.debug_bounds(row_selector).unwrap().center();
        let target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-drop-gap").is_some());
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.selection
                    .as_mut()
                    .unwrap()
                    .conversation
                    .update(cx, |pane, _| pane.list_task = Some(Task::ready(())));
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-drop-gap").is_none());
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.selection
                    .as_mut()
                    .unwrap()
                    .conversation
                    .update(cx, |pane, _| pane.list_task = None);
            });
        });
        cx.simulate_mouse_up(target, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            list_conversations(&projects, &project)
                .unwrap()
                .iter()
                .find(|row| row.id == existing)
                .unwrap()
                .pin_order,
            None
        );

        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.load_chat(created.clone(), false, window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let actions = cx.debug_bounds("active-chat-actions").unwrap().center();
        cx.simulate_click(actions, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down down enter");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            let draft = pane
                .draft
                .as_ref()
                .expect("rename menu should open the input");
            assert_eq!(draft.id, created);
            assert!(draft.input.read(app).focus_handle(app).is_focused(window));
        });
        cx.simulate_input("Literature review");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            load_conversation(&projects, &project, &created)
                .unwrap()
                .title
                .as_deref(),
            Some("Literature review")
        );
        cx.update(|window, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            assert!(chat.draft.is_none());
            assert!(
                chat.rows
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .iter()
                    .any(|row| row.summary.id == created && row.rename_focus.is_focused(window))
            );
        });

        update_chat_sidebar(&projects, &project, &neighbor, ChatSidebarAction::Unpin).unwrap();
        cx.update(|_, app| library.update(app, |view, cx| view.refresh_conversation_list(cx)));
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-section/Pinned").is_none());
        assert!(cx.debug_bounds("chat-section/Recent").is_none());

        let source = cx.debug_bounds(row_selector).unwrap().center();
        let pin_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
        let target = pin_zone.center();
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-drop-gap").is_some());
        assert!(cx.debug_bounds("chat-section/Pinned").is_some());
        let expanded_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
        let recent_top = point(target.x, expanded_zone.bottom() + px(2.));
        cx.simulate_mouse_move(recent_top, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("chat-section/Pinned").is_none());
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            let lift = pane.chat_lift.upgrade().unwrap();
            assert!(
                lift.gap
                    .get()
                    .is_some_and(|gap| gap.landing == (ChatSection::Recent, 0))
            );
        });
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(recent_top, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(
            list_conversations(&projects, &project)
                .unwrap()
                .iter()
                .find(|row| row.id == existing)
                .is_some_and(|row| row.pin_order.is_none())
        );

        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let source = cx.debug_bounds(row_selector).unwrap().center();
        let target = cx.debug_bounds("chat-pin-drop-zone").unwrap().center();
        cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let expanded_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
        let expanded_target = point(target.x, expanded_zone.bottom() - px(2.));
        cx.simulate_mouse_move(expanded_target, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        let lifted = cx.debug_bounds(row_selector).unwrap();
        cx.simulate_mouse_up(expanded_target, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!((cx.debug_bounds(row_selector).unwrap().top() - lifted.top()).abs() <= px(1.));
        assert!(
            list_conversations(&projects, &project)
                .unwrap()
                .iter()
                .any(|row| row.id == existing && row.pin_order.is_some())
        );
    }
}
