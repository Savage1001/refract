use super::{
    Library, Navigation, Palette, Selection, WriteLane, asset_image,
    vertically_lifted_card::{CardPosition, SlidingCard, VerticallyLiftedCard},
};
use gpui::{
    App, Bounds, BoxShadow, Context, DragMoveEvent, Entity, ExternalPaths, FocusHandle, Focusable,
    FollowMode, FontWeight, KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton,
    MouseDownEvent, ObjectFit, Pixels, ScrollHandle, SharedString, StyledText, Subscription, Task,
    WeakEntity, Window, canvas, div, img, list, point, prelude::*, px, rgb, rgba, svg,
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
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    io,
    path::PathBuf,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

mod assistant;
mod composer;
mod markdown;
pub(crate) mod models;
mod sidebar;
mod thumbnails;
pub(super) mod titles;
use assistant::{InstalledProvider, PendingPrompt, RunningTurn, installed_providers};
use composer::Composer;
pub(super) use composer::init;
use thumbnails::{AttachmentPreviews, ConversationThumbnails};

const CHAT_SECTION_HEADER_HEIGHT: f32 = 22.;
const CHAT_CARD_ACTION_SIZE: f32 = 24.;
const CHAT_CARD_LOGO_SIZE: f32 = 16.;
const CHAT_CARD_TOP_INSET: f32 = 10.;
/// Extra space the message list measures above and below the viewport, so
/// scrolling does not pop items in at the edges.
const MESSAGE_LIST_OVERDRAW: f32 = 300.;
/// Resting / active widths of the split-mode resize grab pill. The
/// transition itself runs on `workspace_motion::LAYOUT_DURATION` with
/// `layout_ease`, like every other pane animation in Refract.
const GRAB_REST_WIDTH: f32 = 44.;
const GRAB_ACTIVE_WIDTH: f32 = 56.;
/// Available middle-region heights for the empty-state variants.
const EMPTY_TALL_MIN: f32 = 210.;
const EMPTY_COMPACT_MIN: f32 = 150.;
/// Header-strip heights used only by the empty-state estimate (the
/// measured height replaces the estimate after the first paint): the
/// split strip is the 24px handle row plus 6/4px padding; the expanded
/// header is the 28px action row plus 14/8px padding.
const SPLIT_HEADER_HEIGHT: f32 = 34.;
const EXPANDED_HEADER_HEIGHT: f32 = 50.;

/// Estimated middle-region height before the first measurement: panel
/// height minus the header strip, the composer footer, and any error
/// banner, clamped at zero.
fn estimated_body_height(
    panel_height: f32,
    header_height: f32,
    composer_height: f32,
    has_error: bool,
) -> f32 {
    (panel_height - header_height - composer_height - if has_error { 22. } else { 0. }).max(0.)
}

/// Height-adaptive welcome/empty state, chosen from the measured (or
/// estimated) height available above the composer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmptyVariant {
    /// Badge + heading + description.
    Tall,
    /// Heading only.
    Compact,
    /// Single subtle muted heading line.
    Ultra,
}

impl EmptyVariant {
    fn from_height(height: f32) -> Self {
        if height > EMPTY_TALL_MIN {
            Self::Tall
        } else if height >= EMPTY_COMPACT_MIN {
            Self::Compact
        } else {
            Self::Ultra
        }
    }
}

/// Whether recording a freshly measured empty-state height must schedule
/// a re-render so the variant from the measurement replaces the one
/// painted from the estimate: always on the first measurement (there is
/// no previous band to compare against, and the estimate can land in
/// the wrong band), afterwards only when the band actually changes.
fn empty_measure_needs_notify(previous: Option<f32>, measured: f32) -> bool {
    previous.is_none_or(|previous| {
        EmptyVariant::from_height(previous) != EmptyVariant::from_height(measured)
    })
}

/// External (OS) files currently dragging over the floating sheet:
/// the paths being dragged, whether the composer can accept them
/// (`ready`) and at least one fits the remaining slots (`valid`),
/// the attachment count they were computed against (`current`, so
/// the preview recomputes if it changes mid-drag), and the pill
/// label/badge to render. `started` drives the overlay fade-in over
/// `workspace_motion::LAYOUT_DURATION`.
#[derive(Clone)]
pub(super) struct ExternalDropPreview {
    paths: Vec<PathBuf>,
    ready: bool,
    current: usize,
    valid: bool,
    label: SharedString,
    show_badge: bool,
    started: Instant,
}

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
    pending_changes: VecDeque<(Change, Instant)>,
    list_task: Option<Task<()>>,
    title_jobs: HashMap<ConversationId, titles::TitleJob>,
    image_task: Option<Task<()>>,
    thumbnails: ConversationThumbnails,
    /// Virtualized message list state. Top alignment preserves the old
    /// scroll behaviour in every regime (top-packing when the history
    /// fits the viewport, prompt anchoring when the tail fills it, and
    /// walk-up filling in between — the old max-offset clamp outcomes);
    /// histories without a prompt scroll to the end explicitly.
    message_list: ListState,
    /// Pending scroll anchor to the latest prompt: `(message index,
    /// painted)` where `painted` marks that a post-`scroll_to` list
    /// paint has completed (so `AssistantReply::render` has run and
    /// incremented `reply_parses` for any async parse). The anchor
    /// stays set through the initial `scroll_to`, flips to painted on
    /// that first paint, and is only consumed on a subsequent frame
    /// once `reply_parses` reaches zero — so it measures final reply
    /// heights instead of 0px placeholders.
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
    draft: Option<NameDraft>,
    composer: Option<Composer>,
    providers: Vec<InstalledProvider>,
    providers_loaded: bool,
    /// Bumped by every account-driven provider refresh, so a slower
    /// earlier reload cannot overwrite a newer one.
    providers_generation: u64,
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
    pub(super) sheet_mix: Cell<f32>,
    /// Library write-lane state for the composer controls, set by the
    /// parent render alongside the slide props (a Library-only write
    /// start/finish must bust the cached pane or the composer enables
    /// stale).
    pub(super) entry_write_busy: Cell<bool>,
    pub(super) idle_busy: Cell<bool>,
    /// Basename of the active file, handed in by the parent Library
    /// render (which owns the selection) alongside the slide props, for
    /// the expanded-mode Clean Flush header.
    pub(super) active_file_name: RefCell<Option<SharedString>>,
    /// Split-mode grab-pill hover state (focus/drag arrive separately as
    /// `highlighted` from the Library) and its width animation: the pill
    /// eases between the resting and active widths over
    /// `workspace_motion::LAYOUT_DURATION`.
    grab_hovered: Cell<bool>,
    /// External OS file drag hovering the sheet, if any (see
    /// `ExternalDropPreview`); cleared on drop, drag-leave, and when
    /// the platform drag ends without a drop.
    pub(super) external_drop: RefCell<Option<ExternalDropPreview>>,
    grab_active: Cell<bool>,
    grab_width: Cell<f32>,
    grab_from: Cell<f32>,
    grab_start: Cell<Option<Instant>>,
    /// Last measured height of the middle region (history container),
    /// reported from its prepaint hook so the empty state can adapt to
    /// the real available height while the pane height changes. `Rc`
    /// because the prepaint closure is `'static`.
    body_height: Rc<Cell<Option<f32>>>,
    /// Renders of this pane; lets tests prove pane-local notifications.
    pub(super) render_count: usize,
    /// Global theme changes bust the cached subtree (palette colors are
    /// read at render time and are not part of the cache key).
    _theme_subscription: Option<Subscription>,
}

/// Manual `Default` because `ListState` has no `Default` implementation;
/// every other field takes its plain default.
impl Default for ConversationPane {
    fn default() -> Self {
        Self {
            sidebar_open: Default::default(),
            active: Default::default(),
            history: Default::default(),
            rows: Default::default(),
            chat_list_scroll: Default::default(),
            chat_card_positions: Default::default(),
            chat_drop_origin: Default::default(),
            chat_section_motion: Default::default(),
            chat_grab_y: Default::default(),
            chat_lift: Default::default(),
            load_task: Default::default(),
            pending_changes: VecDeque::new(),
            list_task: Default::default(),
            title_jobs: Default::default(),
            image_task: Default::default(),
            thumbnails: Default::default(),
            message_list: ListState::new(0, ListAlignment::Top, px(MESSAGE_LIST_OVERDRAW)),
            prompt_anchor: Default::default(),
            reply_parses: Default::default(),
            arriving_message: Default::default(),
            reply_sources: Default::default(),
            draft: Default::default(),
            composer: Default::default(),
            providers: Default::default(),
            providers_loaded: Default::default(),
            providers_generation: Default::default(),
            provider: Default::default(),
            model_menu: Default::default(),
            model_anchor: Default::default(),
            model_trigger: Default::default(),
            models: Default::default(),
            running: Default::default(),
            announcement: Default::default(),
            error: Default::default(),
            owner: Default::default(),
            editor_shown: Default::default(),
            animated: Default::default(),
            sheet_mix: Default::default(),
            entry_write_busy: Default::default(),
            idle_busy: Default::default(),
            active_file_name: Default::default(),
            grab_hovered: Default::default(),
            external_drop: Default::default(),
            grab_active: Default::default(),
            grab_width: Cell::new(GRAB_REST_WIDTH),
            grab_from: Cell::new(GRAB_REST_WIDTH),
            grab_start: Default::default(),
            body_height: Default::default(),
            render_count: Default::default(),
            _theme_subscription: Default::default(),
        }
    }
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

    /// Display title for the expanded-mode header: the saved title, else
    /// the first prompt (mirroring the sidebar summary fallback), else a
    /// generic new-chat label.
    fn header_title(&self) -> String {
        if let Some(title) = self
            .history
            .as_ref()
            .and_then(|history| history.title.as_deref())
            .filter(|title| !title.is_empty())
        {
            return title.to_owned();
        }
        if let Some(Message::User { text, .. }) = self.history.as_ref().and_then(|history| {
            history
                .messages
                .iter()
                .find(|message| matches!(message, Message::User { .. }))
        }) {
            let mut count = 0;
            let title: String = text
                .chars()
                .take_while(|character| {
                    count += character.len_utf16();
                    count <= 50
                })
                .collect();
            if !title.is_empty() {
                return title;
            }
        }
        if self.active.as_str() == "default" {
            "Chat".into()
        } else {
            "New chat".into()
        }
    }

    /// Whether an assistant turn is currently running in this pane.
    /// The projects-directory move waits for running turns (their
    /// tool writes target the project tree) before transferring.
    pub(super) fn has_active_turn(&self) -> bool {
        self.running.is_some()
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

    /// The chat-divider handle, built here because it lives in this
    /// pane's top strip; drag state itself lives on the Library and the
    /// listeners bridge to it (discrete drags, not streaming churn). The
    /// pill eases between its resting and active widths/colors while
    /// hovered, keyboard-focused, or mid-drag (`highlighted` covers the
    /// latter two, as reported by the Library).
    fn chat_resize_handle(
        &self,
        palette: Palette,
        height: f32,
        highlighted: bool,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let target = if highlighted || self.grab_hovered.get() {
            GRAB_ACTIVE_WIDTH
        } else {
            GRAB_REST_WIDTH
        };
        let active = target == GRAB_ACTIVE_WIDTH;
        let now = cx.background_executor().now();
        if active != self.grab_active.get() {
            self.grab_active.set(active);
            self.grab_from.set(self.grab_width.get());
            self.grab_start
                .set(if cx.reduce_motion() { None } else { Some(now) });
        }
        let width = if cx.reduce_motion() {
            self.grab_width.set(target);
            target
        } else if let Some(start) = self.grab_start.get() {
            if let Some(progress) = super::workspace_motion::layout_progress(start, now) {
                if window.is_visible() {
                    window.request_animation_frame();
                }
                let from = self.grab_from.get();
                let width = from + (target - from) * progress;
                self.grab_width.set(width);
                width
            } else {
                self.grab_start.set(None);
                self.grab_width.set(target);
                target
            }
        } else {
            self.grab_width.set(target);
            target
        };
        let mix = ((width - GRAB_REST_WIDTH) / (GRAB_ACTIVE_WIDTH - GRAB_REST_WIDTH)).clamp(0., 1.);
        let pill_color = crate::palette::mix_color(palette.sheet_rim, palette.focus, mix);
        div()
            .id("chat-resize")
            .debug_selector(|| "chat-resize".to_owned())
            .tab_index(4)
            .track_focus(focus)
            .flex_1()
            .min_w(px(0.))
            .h(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_row_resize()
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                view.grab_hovered.set(*hovered);
                cx.notify();
            }))
            .child(
                div()
                    .debug_selector(|| "chat-grab-pill".to_owned())
                    .flex_none()
                    .w(px(width))
                    .h(px(3.))
                    .rounded_full()
                    .bg(rgb(pill_color)),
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
                    // Rest the pill even though the drag-end itself does
                    // not change the cached pane style.
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if let Some(owner) = view.owner.clone() {
                        let _ = owner.update(cx, |library, cx| library.end_divider_drag(cx));
                    }
                    cx.notify();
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
        // The empty-state height measurement belongs to the previous
        // conversation's pane geometry (mode, docked height, composer
        // draft). Clear it so a newly shown conversation estimates from
        // the current layout and re-measures on its first paint instead
        // of inheriting the stale band, which could paint the Tall
        // welcome into a short pane over the composer.
        self.body_height.set(None);
        self.reply_parses = Rc::new(Cell::new(0));
        self.arriving_message.set(None);
        self.prompt_anchor.set(
            history
                .messages
                .iter()
                .rposition(|message| matches!(message, Message::User { .. }))
                .map(|index| (index, false)),
        );
        self.history = Some(history);
        // A fresh history invalidates every measured item height, so the
        // list resets instead of splicing. Without a user prompt there
        // is no anchor to apply, so follow the tail explicitly,
        // matching the old scroll-to-bottom default. Tail-following
        // (unlike a one-shot scroll_to_end) keeps the end across the
        // placeholder-height frames while async reply parses land.
        self.message_list.reset(self.message_list_item_count());
        if !self.apply_prompt_anchor() {
            self.message_list.set_follow_mode(FollowMode::Tail);
        }
    }

    /// Number of list items: one per history message, plus the pending
    /// prompt and the trailing assistant-status item rendered after
    /// them while a turn is running. The status stays inside the
    /// scrollable list so it sits right below the latest message; only
    /// the idle 1px live region lives outside the list.
    fn message_list_item_count(&self) -> usize {
        self.history
            .as_ref()
            .map_or(0, |history| history.messages.len())
            + usize::from(
                self.running
                    .as_ref()
                    .is_some_and(|turn| turn.pending.is_some()),
            )
            // Steers the worker has not persisted yet render
            // optimistically after the pending prompt; once saved they
            // join `history.messages` above and drop out of this count.
            + self.running.as_ref().map_or(0, |turn| {
                turn.steers
                    .iter()
                    .filter(|steer| !steer.persisted && !steer.failed)
                    .count()
            })
            + usize::from(self.running.is_some())
    }

    /// Place the anchored item at the top of the list. Two-phase, so the anchor is
    /// never consumed before the first paint has had its chance to
    /// start async reply parses:
    ///
    /// - Unpainted (`painted == false`): `scroll_to` the item so the
    ///   first paint mounts it (starting any parses) and keep the
    ///   anchor set; the history div's prepaint hook flips it to
    ///   painted once that paint completes.
    /// - Painted with parses still in flight: defer without consuming
    ///   or re-scrolling; the anchor retries on later frames.
    /// - Painted with no parses in flight: consume the anchor and
    ///   re-apply `scroll_to` against final reply heights.
    ///
    /// Returning true for a pending anchor keeps callers from falling
    /// back to scroll-to-end while it is merely deferred/unpainted.
    fn apply_prompt_anchor(&self) -> bool {
        let Some((index, painted)) = self.prompt_anchor.get() else {
            return false;
        };
        if painted && self.reply_parses.get() != 0 {
            return true;
        }
        if painted {
            self.prompt_anchor.set(None);
        }
        self.message_list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        // Converting to Normal (not just stopping following) keeps the
        // placeholder-height walk-up frames from re-engaging tail
        // following via the list's at-bottom check, which would jump
        // the view to the end before the anchor lands.
        self.message_list.set_follow_mode(FollowMode::Normal);
        true
    }

    /// Keep the list's item count in step with the history and the
    /// pending prompt. Appends and pending toggles land on the pane from
    /// turn notices (and, in tests, direct field writes), so the diff is
    /// reconciled here at render time: growth splices new items in at
    /// the end and shrinkage splices the tail off. A pending prompt that
    /// is saved in place keeps its index and measured height because the
    /// count does not change. History replacement goes through
    /// `show_history`, which resets instead.
    fn sync_message_list(&self) {
        let desired = self.message_list_item_count();
        let current = self.message_list.item_count();
        if desired > current {
            self.message_list
                .splice(current..current, desired - current);
        } else if desired < current {
            self.message_list.splice(desired..current, 0);
        }
        self.apply_prompt_anchor();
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

/// Gradient stops for the top scroll fade: the sheet color at full
/// alpha fading to the same RGB at zero alpha. Fading to transparent
/// black instead would smear gray over the list in Light mode, where
/// the sheet is white.
fn scroll_fade_colors(palette: Palette) -> (gpui::Hsla, gpui::Hsla) {
    (
        rgb(palette.sheet_bg).into(),
        rgb(palette.sheet_bg).opacity(0.).into(),
    )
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
                pane_for_task.update(cx, |pane, _| pane.image_task = None);
                if library.project_open_sequence != sequence
                    || library.selection.is_none()
                    || !library.is_active_tab()
                    || window.has_active_dialog(cx)
                {
                    return;
                }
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
        let pane = pane_entity.read(cx);
        let needs_providers = !pane.providers_loaded;
        let providers_generation = pane.providers_generation;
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
                        if let Some(providers) = providers
                            && pane.providers_generation == providers_generation
                        {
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
        // A sidebar drag preview belongs to the tab it started on.
        self.project_external_drop = None;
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

    pub(super) fn has_pending_conversation_changes(&self, cx: &Context<Self>) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| !selection.conversation.read(cx).pending_changes.is_empty())
    }

    pub(super) fn capture_new_chat(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control
            && modifiers.shift
            && !modifiers.alt
            && !modifiers.platform
            && event.keystroke.key.eq_ignore_ascii_case("o")
            && self.is_active_tab()
            && self.selection.as_ref().is_some_and(|selection| {
                self.displayed_panes(selection, f32::from(window.viewport_size().width))
                    .agent
            })
            && !window.has_active_dialog(cx)
            && !self.busy(WriteLane::DRAFTS_ONLY)
            && !self.has_pending_navigation()
            && !self.preparing_exit()
        {
            cx.stop_propagation();
            window.prevent_default();
            if !event.is_held {
                self.change_conversation(Change::Create, window, cx);
            }
        }
    }

    fn block_chat_switch(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.conversation.read(cx).running.is_some())
        {
            self.show_toast(
                "Wait for the agent to finish before switching chats.",
                true,
                window,
                cx,
            );
            return true;
        }
        false
    }

    fn change_conversation(&mut self, change: Change, window: &Window, cx: &mut Context<Self>) {
        let writable = !self.busy(WriteLane::PROJECT_READY) && !self.has_pending_navigation();
        if self.selection.is_none()
            || (matches!(change, Change::Create) && self.block_chat_switch(window, cx))
        {
            return;
        }
        if !matches!(change, Change::Generated { .. })
            && (!writable || self.has_pending_conversation_changes(cx))
        {
            if !self.preparing_exit() {
                self.queue_conversation_change(change, window, cx);
            }
        } else if writable {
            self.start_conversation_change(change, window, cx);
        }
    }

    fn queue_conversation_change(
        &mut self,
        change: Change,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.selection.as_ref().unwrap().conversation.clone();
        let sequence = self.project_open_sequence;
        let executor = cx.background_executor().clone();
        let start_worker = pane.update(cx, |pane, cx| {
            let was_empty = pane.pending_changes.is_empty();
            pane.pending_changes
                .push_back((change, executor.now() + Duration::from_secs(5)));
            pane.error = Some("Waiting for the current project operation to finish…".into());
            cx.notify();
            was_empty
        });
        if !start_worker {
            return;
        }
        cx.spawn_in(window, async move |library, cx| {
            loop {
                let delay = library
                    .update_in(cx, |library, window, cx| {
                        if library.project_open_sequence != sequence {
                            return None;
                        }
                        let pane = library.selection.as_ref()?.conversation.clone();
                        let (change, deadline) = pane.read(cx).pending_changes.front()?;
                        let now = executor.now();
                        // A tab close waits for queued chat writes to start and finish.
                        let closing_tab = matches!(
                            library.pending_navigations.front(),
                            Some(Navigation::CloseProjectTab)
                        );
                        let ready = !library.busy(WriteLane::PROJECT_READY)
                            && (closing_tab || !library.has_pending_navigation())
                            && !library.preparing_exit()
                            && (!matches!(change, Change::Create)
                                || pane.read(cx).load_task.is_none());
                        if now < *deadline && !ready {
                            return Some((*deadline - now).min(Duration::from_millis(50)));
                        }
                        let (change, deadline) =
                            pane.update(cx, |pane, _| pane.pending_changes.pop_front().unwrap());
                        if ready && now <= deadline {
                            library.start_conversation_change(change, window, cx);
                        } else {
                            pane.update(cx, |pane, cx| {
                                pane.error = Some("The project is still busy. Try again.".into());
                                cx.notify();
                            });
                            if closing_tab {
                                library.pending_navigations.pop_front();
                                library.finish_project_tab_close(false, window, cx);
                            }
                        }
                        (!pane.read(cx).pending_changes.is_empty()).then_some(Duration::ZERO)
                    })
                    .ok()
                    .flatten();
                let Some(delay) = delay else { break };
                executor.timer(delay).await;
            }
        })
        .detach();
    }

    fn start_conversation_change(
        &mut self,
        change: Change,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let sequence = self.project_open_sequence;
        let creating = matches!(change, Change::Create);
        if creating && pane_entity.read(cx).load_task.is_some() {
            return;
        }
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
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
                library.resume_after_write(window, cx);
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

    pub(super) fn docked_agent_height(
        &self,
        pane: &ConversationPane,
        window: &Window,
        cx: &App,
    ) -> f32 {
        let pending = pane.running.as_ref().and_then(RunningTurn::pending_message);
        let has_messages = pending.is_some()
            || pane.running.as_ref().is_some_and(|turn| {
                turn.steers
                    .iter()
                    .any(|steer| !steer.persisted && !steer.failed)
            })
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
            f32::from(self.workspace_viewport_height(window, cx)),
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
        // Expanded mode unmounts the grab pill without a MouseExit, so a
        // hover started in split mode would otherwise stick at the active
        // width forever. Clear the hover/animation state cleanly whenever
        // the pill is not on screen.
        if !editor_shown
            && (self.grab_hovered.get()
                || self.grab_active.get()
                || self.grab_start.get().is_some())
        {
            self.grab_hovered.set(false);
            self.grab_active.set(false);
            self.grab_start.set(None);
            self.grab_width.set(GRAB_REST_WIDTH);
            self.grab_from.set(GRAB_REST_WIDTH);
        }
        // An external drag that left the window (or ended without a
        // drop) never reaches the drop handler, so a preview whose
        // platform drag is gone must not stick on screen. A modal
        // dialog opening mid-drag likewise suppresses the preview
        // until the drag ends (drop handlers re-check too).
        if self.external_drop.borrow().is_some()
            && (!cx.has_active_drag() || window.has_active_dialog(cx))
        {
            self.external_drop.borrow_mut().take();
        }
        let sheet_k = self.sheet_mix.get();
        // The docked height depends on this pane's own messages, so it is
        // computed from `self` here rather than read back through the
        // Library (which would re-read this entity while it renders).
        let has_messages = self
            .running
            .as_ref()
            .and_then(RunningTurn::pending_message)
            .is_some()
            || self.running.as_ref().is_some_and(|turn| {
                turn.steers
                    .iter()
                    .any(|steer| !steer.persisted && !steer.failed)
            })
            || self.history.as_ref().is_some_and(|chat| {
                chat.messages.iter().any(|message| {
                    matches!(
                        message,
                        Message::User { .. } | Message::Assistant { .. } | Message::Error { .. }
                    )
                })
            });
        let (height, messages_focus, chat_highlighted, chat_focus, workspace_height) = self
            .owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, cx| {
                        let selection = library.selection.as_ref();
                        let viewport = window.viewport_size();
                        let pane_height = f32::from(library.workspace_viewport_height(window, cx));
                        let height = selection
                            .map(|_| {
                                library.workspace_layout.chat_height(
                                    f32::from(viewport.width),
                                    pane_height,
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
                            pane_height,
                        )
                    })
                    .ok()
            })
            .unwrap_or((0., None, false, cx.focus_handle(), 0.));
        let entry_write_busy = self.entry_write_busy.get();
        let idle_busy = self.idle_busy.get();
        let pending = self.running.as_ref().and_then(RunningTurn::pending_message);
        // Height available to the middle region, for the adaptive empty
        // state: the pane height minus the header strip and the composer
        // footer. Outside slide animations the pane height is known
        // exactly (the docked chat height, or the full workspace height
        // when expanded); during a slide the last measured middle height
        // stands in until the next paint reports the new one.
        let header_height = if editor_shown {
            SPLIT_HEADER_HEIGHT
        } else {
            EXPANDED_HEADER_HEIGHT
        };
        let (composer_lines, composer_has_attachments) = self
            .composer
            .as_ref()
            .map(|composer| {
                (
                    (composer.input.read(cx).value().matches('\n').count() + 1).min(6),
                    !composer.attachments.is_empty(),
                )
            })
            .unwrap_or((1, false));
        let textarea_estimate = 36f32.max((composer_lines as f32 * 19.5 + 8.).min(128.));
        let composer_estimate =
            18. + 12. + textarea_estimate + if composer_has_attachments { 72. } else { 0. };
        let panel_height = if editor_shown && !animated {
            height
        } else if !editor_shown && !animated {
            workspace_height
        } else {
            0.
        };
        let estimated_body = estimated_body_height(
            panel_height,
            header_height,
            composer_estimate,
            self.error.is_some(),
        );
        // The measured middle-region height (recorded by the history
        // prepaint hook in the empty state) always wins once available:
        // the estimate only counts explicit newlines, so soft-wrapped
        // drafts and error banners would pick the wrong variant, and
        // during slides the estimate has no panel height at all.
        let body_height = self.body_height.get().unwrap_or(estimated_body);
        let empty_variant = EmptyVariant::from_height(body_height);
        let expand_button = |label: &'static str,
                             aria: &'static str,
                             cx: &Context<Self>|
         -> gpui::Stateful<gpui::Div> {
            chat_button("expand-chat", palette, cx, move |view, window, cx| {
                if let Some(owner) = view.owner.clone() {
                    window.defer(cx, move |window, app| {
                        let _ = owner.update(app, |library, cx| {
                            library.expand_workspace_chat(editor_shown, window, cx)
                        });
                    });
                }
            })
            .aria_label(aria)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(label)
        };
        let new_chat_button = |cx: &Context<Self>| -> gpui::Stateful<gpui::Div> {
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
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .tooltip(|window, cx| Tooltip::new("New chat").build(window, cx))
            .child(
                svg()
                    .path("refract/plus.svg")
                    .size(px(16.))
                    .text_color(rgb(palette.muted)),
            )
        };
        let header = if editor_shown {
            // Split mode: a compact handle strip — quiet label, the
            // animated grab pill in the center, pill expand + circular
            // new-chat buttons on the right.
            div()
                .id("chat-header")
                .debug_selector(|| "chat-header".into())
                .flex()
                .flex_none()
                .items_center()
                .pt(px(6.))
                .pb(px(4.))
                .px(px(14.))
                .child(
                    div()
                        .debug_selector(|| "chat-header-label".into())
                        .w(px(104.))
                        .flex_none()
                        .truncate()
                        .text_size(px(10.5))
                        .text_color(rgb(palette.muted))
                        .child(if has_messages { "Chat" } else { "" }),
                )
                .child(self.chat_resize_handle(
                    palette,
                    height,
                    chat_highlighted,
                    &chat_focus,
                    window,
                    cx,
                ))
                .child(
                    div()
                        .w(px(104.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            expand_button("Expand", "Expand chat", cx)
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(palette.sheet_rim))
                                .px(px(10.))
                                .h(px(24.))
                                .text_size(px(10.5)),
                        )
                        .child(
                            new_chat_button(cx)
                                .size(px(24.))
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(palette.sheet_rim)),
                        ),
                )
        } else {
            // Expanded / standalone mode: the Clean Flush header — the
            // conversation title and active file name on one baseline, no
            // enclosing pill or status dot, with quiet ghost actions.
            div()
                .id("chat-header")
                .debug_selector(|| "chat-header".into())
                .flex()
                .flex_none()
                .items_center()
                .px(px(20.))
                .pt(px(14.))
                .pb(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .items_baseline()
                        .gap(px(6.))
                        .child(
                            div()
                                .debug_selector(|| "chat-title".into())
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(13.5))
                                .line_height(px(19.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette.text))
                                .child(self.header_title()),
                        )
                        .children(self.active_file_name.borrow().clone().map(|name| {
                            div()
                                .debug_selector(|| "chat-active-file".into())
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(rgb(palette.muted))
                                .child(name)
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            expand_button("Show editor", "Show editor", cx)
                                .rounded(px(6.))
                                .px(px(10.))
                                .h(px(28.))
                                .text_size(px(11.)),
                        )
                        .child(new_chat_button(cx).size(px(28.)).rounded(px(6.))),
                )
        };
        self.sync_message_list();
        if self.prompt_anchor.get().is_some() {
            // Prompt anchor still pending (unpainted, or deferred on
            // in-flight reply parses — see `apply_prompt_anchor`);
            // keep rendering frames coming until it resolves.
            window.request_animation_frame();
        }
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
        let anchor_cell = self.prompt_anchor.clone();
        let anchor_parses = self.reply_parses.clone();
        let anchor_list = self.message_list.clone();
        let measure_cell = self.body_height.clone();
        let measure_view = cx.weak_entity();
        // Only the empty-state wrapper reports its height: in every other
        // state the first child is the message list (or a loading label),
        // whose bounds must not pose as the empty-state measurement.
        let measure_enabled = pending.is_none()
            && self
                .history
                .as_ref()
                .is_some_and(|history| history.messages.is_empty());
        let history = div()
            .on_children_prepainted(move |child_bounds, window, cx| {
                // Record the real middle-region height (the list, or the
                // empty-state container, fills it) so the empty state can
                // re-variant in step with resize drags and pane slides.
                if measure_enabled && let Some(bounds) = child_bounds.first().copied() {
                    let measured = f32::from(bounds.size.height);
                    let previous = measure_cell.get();
                    measure_cell.set(Some(measured));
                    if empty_measure_needs_notify(previous, measured) {
                        let view = measure_view.clone();
                        window.defer(cx, move |_, cx| {
                            let _ = view.update(cx, |_, cx| cx.notify());
                        });
                    }
                }
                match anchor_cell.get() {
                    // First list paint after the initial scroll_to:
                    // item renders have run, so any async reply parse
                    // has incremented `reply_parses` by now.
                    Some((index, false)) => anchor_cell.set(Some((index, true))),
                    // A subsequent painted frame with no parses in
                    // flight: re-apply against final heights, then
                    // release the anchor.
                    Some((index, true)) if anchor_parses.get() == 0 => {
                        anchor_cell.set(None);
                        anchor_list.scroll_to(ListOffset {
                            item_ix: index,
                            offset_in_item: px(0.),
                        });
                        anchor_list.set_follow_mode(FollowMode::Normal);
                        window.defer(cx, |window, _| window.refresh());
                    }
                    _ => {}
                }
            })
            .id("chat-messages")
            .debug_selector(|| "chat-messages".into())
            .when_some(messages_focus.clone(), |messages, focus| {
                messages.track_focus(&focus)
            })
            .role(gpui::Role::Group)
            .aria_label("Conversation messages")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .pt(px(2.));
        let history = match &self.history {
            None if self.error.is_none() => history.px(px(20.)).child("Loading conversation…"),
            None => history,
            Some(history_data) if history_data.messages.is_empty() && pending.is_none() => {
                let empty_state = match empty_variant {
                    EmptyVariant::Tall => div()
                        .debug_selector(|| "empty-state".into())
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .debug_selector(|| "empty-badge".into())
                                .flex_none()
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(palette.sheet_rim))
                                .bg(rgb(palette.capsule_bg))
                                .px(px(10.))
                                .py(px(3.))
                                .text_size(px(10.5))
                                .text_color(rgb(palette.focus))
                                .child("Refract Assistant"),
                        )
                        .child(
                            div()
                                .debug_selector(|| "empty-heading".into())
                                .text_size(px(15.))
                                .line_height(px(21.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette.text))
                                .text_center()
                                .child("What are we working on?"),
                        )
                        .child(
                            div()
                                .debug_selector(|| "empty-description".into())
                                .max_w(px(360.))
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(rgb(palette.muted))
                                .text_center()
                                .child("Ask for derivations, LaTeX edits, or citation formatting without leaving your document."),
                        )
                        .into_any_element(),
                    EmptyVariant::Compact => div()
                        .debug_selector(|| "empty-state".into())
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .debug_selector(|| "empty-heading".into())
                                .text_size(px(13.))
                                .line_height(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette.text))
                                .text_center()
                                .child("What are we working on?"),
                        )
                        .into_any_element(),
                    EmptyVariant::Ultra => div()
                        .debug_selector(|| "empty-state".into())
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .py(px(2.))
                        .child(
                            div()
                                .debug_selector(|| "empty-heading".into())
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(rgb(palette.muted))
                                .opacity(0.72)
                                .text_center()
                                .child("What are we working on?"),
                        )
                        .into_any_element(),
                };
                history.px(px(20.)).child(
                    // Centered in the flexible middle region above
                    // the composer; adapts to the measured height
                    // as the pane is resized.
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(empty_state),
                )
            }
            Some(conversation) => {
                let view = cx.weak_entity();
                let pending_index = conversation.messages.len();
                let has_pending = pending.is_some();
                // List items report visible attachment tokens into the
                // same set the panel observes (see `with_visible`).
                let previews_visible = previews.visible_set();
                history
                    .child(
                        list(self.message_list.clone(), move |index, window, app| {
                            // The list only calls this for items near the
                            // viewport. Read the pane back through the app to
                            // build each visible item from current state.
                            let rendered = view.read_with(app, |pane, _| {
                                let history_len = pane
                                    .history
                                    .as_ref()
                                    .map_or(0, |history| history.messages.len());
                                let pending_count = usize::from(
                                    pane.running
                                        .as_ref()
                                        .is_some_and(|turn| turn.pending.is_some()),
                                );
                                let unpersisted_count = pane.running.as_ref().map_or(0, |turn| {
                                    turn.steers
                                        .iter()
                                        .filter(|steer| !steer.persisted && !steer.failed)
                                        .count()
                                });
                                // Trailing assistant-status item: inside the
                                // scrollable list so it sits right below the
                                // latest message instead of at the pane bottom.
                                if pane.running.is_some()
                                    && index == history_len + pending_count + unpersisted_count
                                {
                                    // Top margin separates the status from the
                                    // preceding message block's bottom margin.
                                    // In expanded mode the pill sits in the
                                    // centered reading column with the messages.
                                    return div()
                                        .pt(px(12.))
                                        .pb(px(24.))
                                        .when(!pane.editor_shown.get(), |row| {
                                            row.w_full().max_w(px(600.)).mx_auto()
                                        })
                                        .child(pane.assistant_status(palette, Some(window), app))
                                        .into_any_element();
                                }
                                let previews = AttachmentPreviews::with_visible(
                                    &pane.thumbnails,
                                    previews_visible.clone(),
                                );
                                let pending_message = (index == history_len)
                                    .then(|| {
                                        pane.running.as_ref().and_then(RunningTurn::pending_message)
                                    })
                                    .flatten();
                                let steer_message = (index >= history_len + pending_count
                                    && index < history_len + pending_count + unpersisted_count)
                                    .then(|| {
                                        pane.running.as_ref().and_then(|turn| {
                                            let nth = index - history_len - pending_count;
                                            turn.steers
                                                .iter()
                                                .filter(|steer| !steer.persisted && !steer.failed)
                                                .nth(nth)
                                                .map(|steer| {
                                                    (
                                                        steer.prompt.clone().into_steered_message(),
                                                        !steer.acknowledged,
                                                    )
                                                })
                                        })
                                    })
                                    .flatten();
                                let unsupported = Message::Unsupported;
                                let message = if index < history_len {
                                    pane.history
                                        .as_ref()
                                        .and_then(|history| history.messages.get(index))
                                } else if let Some((message, _)) = &steer_message {
                                    Some(message)
                                } else {
                                    pending_message.as_ref()
                                }
                                .unwrap_or(&unsupported);
                                // Steer marker state: unpersisted steers are
                                // always waiting; a persisted steer waits
                                // until its acknowledgement lands. History
                                // loaded without a running turn is read.
                                let steer_waiting = if let Some((_, waiting)) = &steer_message {
                                    Some(*waiting)
                                } else if matches!(message, Message::User { steered: true, .. }) {
                                    Some(
                                        pane.running
                                            .as_ref()
                                            .and_then(|turn| {
                                                turn.steers.iter().find(|steer| {
                                                    steer.message_index == Some(index)
                                                })
                                            })
                                            .is_some_and(|steer| !steer.acknowledged),
                                    )
                                } else {
                                    None
                                };
                                let is_user = matches!(message, Message::User { .. });
                                let element = message_content(
                                    index,
                                    message,
                                    &previews,
                                    pane,
                                    palette,
                                    &view,
                                    steer_waiting,
                                )
                                .when_some(
                                    arrival.filter(|(target, _)| *target == index),
                                    |block, (_, progress)| {
                                        block.opacity(progress).when(is_user, |block| {
                                            block.relative().top(px(5. * (1. - progress)))
                                        })
                                    },
                                );
                                let element = if has_pending && index == pending_index {
                                    element.debug_selector(|| "pending-assistant-prompt".into())
                                } else {
                                    element
                                };
                                // Measure the gaps with each row. List padding is
                                // excluded from the GPUI scrollbar range.
                                div()
                                    .w_full()
                                    .pt(px(12.))
                                    .pb(px(if index + 1 == pane.message_list_item_count() {
                                        32.
                                    } else {
                                        4.
                                    }))
                                    .child(element)
                                    .into_any_element()
                            });
                            rendered.unwrap_or_else(|_| div().id(index).into_any_element())
                        })
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .px(px(20.)),
                    )
                    .child(
                        super::desktop_scrollbar(&self.message_list, palette)
                            .axis(gpui_component::scroll::ScrollbarAxis::Vertical),
                    )
                    // Subtle fade where scrolled content disappears at the
                    // top of the viewport; painted only, never hit-tested.
                    .child(
                        div()
                            .debug_selector(|| "chat-scroll-fade".into())
                            .absolute()
                            .top(px(0.))
                            .left(px(0.))
                            .right(px(0.))
                            .h(px(24.))
                            .bg(gpui::linear_gradient(
                                180.,
                                gpui::LinearColorStop {
                                    color: scroll_fade_colors(palette).0,
                                    percentage: 0.,
                                },
                                gpui::LinearColorStop {
                                    color: scroll_fade_colors(palette).1,
                                    percentage: 1.,
                                },
                            )),
                    )
            }
        };
        // As a cached view the pane is laid out at the style size without
        // parent flex stretch, so the sheet sits in a full-size wrapper:
        // the wrapper fills the column and the sheet's own margins apply
        // inside it (w_full + mx on the sheet itself would overflow the
        // bounds by the margins and shift the composer row right).
        //
        // Split mode is a softly elevated floating sheet (10px side and
        // bottom margins, 16px radius, rim border); expanded mode fills
        // the column seamlessly on the sheet surface with no card inset.
        div().w_full().h_full().flex().flex_col().child(
            previews
                .observe(div(), self, cx)
                .id("conversation")
                .debug_selector(|| "conversation".into())
                .relative()
                .flex()
                .flex_col()
                .min_w(px(0.))
                .bg(rgb(palette.sheet_bg))
                .mx(px(10. * sheet_k))
                .mb(px(10. * sheet_k))
                .rounded(px(16. * sheet_k))
                .flex_1()
                .min_h(px(0.))
                .overflow_hidden()
                // External OS files only: GPUI dispatches these by
                // drag type, so internal drags (chat reorder, dividers,
                // file-tree moves) never light the sheet up.
                .on_drag_move::<ExternalPaths>(cx.listener(
                    |pane, event: &DragMoveEvent<ExternalPaths>, window, cx| {
                        pane.update_external_drop_preview(event, window, cx);
                    },
                ))
                .on_drop::<ExternalPaths>(cx.listener(|pane, paths: &ExternalPaths, window, cx| {
                    pane.drop_external_files(paths.paths().to_vec(), window, cx);
                }))
                .when(sheet_k > 0.001, |panel| {
                    panel
                        .border(px(sheet_k))
                        .border_color(rgb(palette.sheet_rim).opacity(sheet_k))
                        .shadow(vec![BoxShadow {
                            inset: false,
                            color: rgba(palette.shadow).opacity(sheet_k).into(),
                            offset: point(px(0.), px(4.)),
                            blur_radius: px(16.),
                            spread_radius: px(0.),
                        }])
                })
                .child(header)
                .children(self.error.clone().map(|error| {
                    div()
                        .px(px(20.))
                        .pt(px(2.))
                        .text_color(rgb(palette.warning))
                        .child(error)
                }))
                .child(history.when(self.running.is_none(), |history| {
                    // Idle: only the 1px live region lives outside
                    // the list; while running the status renders as
                    // a trailing list item (see the list closure).
                    history.child(self.assistant_status(palette, Some(window), cx))
                }))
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
                .children(self.external_drop_overlay(palette, window, cx)),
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
    view: &WeakEntity<ConversationPane>,
    steer_waiting: Option<bool>,
) -> gpui::Stateful<gpui::Div> {
    let block = div()
        .id(index)
        .debug_selector(move || format!("chat-message-{index}"))
        .py(px(10.))
        .w_full()
        .when(!pane.editor_shown.get(), |block| {
            block.max_w(px(600.)).mx_auto()
        })
        .text_size(px(13.))
        .line_height(px(21.45));
    match message {
        Message::User {
            text, attachments, ..
        } => {
            let bubble =
                div()
                    .debug_selector(|| "chat-user-bubble".into())
                    .min_w(px(0.))
                    .max_w(gpui::relative(0.82))
                    .rounded(px(16.))
                    .px(px(14.))
                    .py(px(10.))
                    .bg(rgb(palette.selection))
                    .border_1()
                    .border_color(rgb(palette.sheet_rim))
                    .shadow(vec![BoxShadow {
                        inset: false,
                        color: rgba(palette.shadow).into(),
                        offset: point(px(0.), px(2.)),
                        blur_radius: px(8.),
                        spread_radius: px(0.),
                    }])
                    .child(gpui::text!(id = "prompt-text", text.clone()))
                    .children(attachments.as_ref().filter(|files| !files.is_empty()).map(
                        |files| {
                            div().mt_2().flex().flex_wrap().gap_2().children(
                                files
                                    .iter()
                                    .map(|file| previews.render(file, palette, view)),
                            )
                        },
                    ));
            let block = block.role(gpui::Role::Group).aria_label("You");
            match steer_waiting {
                // T3-style steer marker directly above the bubble:
                // curved-arrow glyph plus muted status text. No dot, no
                // highlight border on the bubble itself.
                Some(waiting) => {
                    let (label, tooltip) = if waiting {
                        (
                            "Steer · waiting to be read",
                            "Waiting for the agent to read this. It reads steers between steps, after a running command finishes.",
                        )
                    } else {
                        ("Steer", "Steered the active turn")
                    };
                    block
                        .flex()
                        .flex_col()
                        .items_end()
                        .child(
                            div()
                                .id(gpui::SharedString::from(format!("steer-marker-{index}")))
                                .debug_selector(|| "steer-marker".into())
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(4.))
                                .mr(px(4.))
                                .mb(px(4.))
                                .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
                                .child(
                                    svg()
                                        .path("refract/steer.svg")
                                        .size(px(12.))
                                        .text_color(rgb(palette.muted)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(palette.muted))
                                        .child(label),
                                ),
                        )
                        .child(bubble)
                }
                None => block.flex().justify_end().child(bubble),
            }
        }
        Message::Assistant { text } => block.child(markdown::assistant_reply(
            index,
            pane.active.as_str().into(),
            pane.reply_parses.clone(),
            pane.reply_source(index, text),
            palette,
        )),
        Message::Error { text } => block
            .rounded(px(8.))
            .px_3()
            .py(px(10.))
            .bg(rgb(palette.error_surface))
            .border_1()
            .border_color(rgb(palette.sheet_rim))
            .text_color(rgb(palette.error))
            .child(text.clone()),
        Message::Handoff { from, to, status } => {
            let caption = match status.as_str() {
                "pending" => "Context handoff pending",
                "failed" => "Context handoff failed",
                _ => "Context handoff",
            };
            block
                .py(px(10.))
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
    fn first_empty_body_measurement_replaces_the_estimate() {
        // No previous measurement: the painted variant came from the
        // estimate, which can land in the wrong band, so the first
        // measurement must re-render even though there is no previous
        // band to compare against. Without this the wrong variant
        // sticks until some unrelated interaction re-renders the pane.
        assert!(empty_measure_needs_notify(None, 206.));
        assert!(empty_measure_needs_notify(None, 400.));
        // Same-band re-measurements stay quiet; band changes re-render.
        assert!(!empty_measure_needs_notify(Some(180.), 160.));
        assert!(empty_measure_needs_notify(Some(400.), 180.));
        assert!(empty_measure_needs_notify(Some(180.), 90.));
    }

    #[test]
    fn estimated_body_height_accounts_for_the_expanded_header() {
        // At a 322px panel the expanded header (50px) plus the 66px
        // single-line composer estimate leaves 206px (Compact). The
        // old 42px header figure estimated 214px (Tall), painting the
        // badge and description into space the measured height later
        // rejects.
        assert_eq!(
            estimated_body_height(322., EXPANDED_HEADER_HEIGHT, 66., false),
            206.
        );
        assert_eq!(
            EmptyVariant::from_height(estimated_body_height(
                322.,
                EXPANDED_HEADER_HEIGHT,
                66.,
                false
            )),
            EmptyVariant::Compact
        );
        // The error banner is counted and the result never goes negative.
        assert_eq!(
            estimated_body_height(100., SPLIT_HEADER_HEIGHT, 66., true),
            0.
        );
    }

    #[test]
    fn showing_a_conversation_clears_the_stale_empty_body_measurement() {
        let mut pane = ConversationPane::default();
        pane.body_height.set(Some(700.));
        pane.show_history(Conversation::default());
        assert_eq!(
            pane.body_height.get(),
            None,
            "an empty conversation must re-estimate and re-measure, not \
             inherit the previous conversation's measured band"
        );
        pane.body_height.set(Some(700.));
        pane.show_history(Conversation {
            messages: vec![Message::User {
                text: "Review please.".into(),
                attachments: None,
                steered: false,
            }],
            ..Default::default()
        });
        assert_eq!(
            pane.body_height.get(),
            None,
            "measurement stops while messages show and must not resurface \
             for the next empty conversation"
        );
    }

    #[test]
    fn scroll_fade_stays_on_the_sheet_rgb_in_both_themes() {
        for palette in [Palette::dark(), Palette::light()] {
            let (top, bottom) = scroll_fade_colors(palette);
            // Same RGB on both stops; only alpha animates. Fading to
            // transparent black would gray-smudge the Light sheet.
            assert_eq!(top.a, 1.);
            assert_eq!(bottom.a, 0.);
            assert_eq!((top.h, top.s, top.l), (bottom.h, bottom.s, bottom.l));
            assert_eq!(top, rgb(palette.sheet_bg).into());
        }
    }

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
mod tests;
