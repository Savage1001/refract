use crate::{Palette, math_image, monospace_font};
use ::markdown::{ParseOptions, mdast::Node};
use gpui::{
    App, Context, IntoElement, Pixels, RenderOnce, SharedString, Styled, Task, Window, div, img,
    prelude::*, px, rems, rgb,
};
use gpui_component::{
    ActiveTheme,
    text::{TextView, TextViewStyle},
    tooltip::Tooltip,
};
use regex::Regex;
use std::{
    borrow::Cow,
    cell::Cell,
    collections::HashMap,
    ops::Range,
    rc::Rc,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use url::Url;

const REPLY_FONT_SIZE: Pixels = px(13.);
const REPLY_LINE_HEIGHT: Pixels = px(21.45);

#[path = "inline_math.rs"]
mod inline_math;
#[path = "math_containers.rs"]
mod math_containers;

pub(super) fn assistant_reply(
    index: usize,
    scope: SharedString,
    pending_parses: Rc<Cell<usize>>,
    source: SharedString,
    palette: Palette,
) -> impl IntoElement {
    AssistantReply {
        index,
        scope,
        pending_parses,
        source,
        palette,
    }
}

#[derive(IntoElement)]
struct AssistantReply {
    index: usize,
    /// Conversation identity scoping the keyed state below: switching
    /// chats reuses message indexes, and an unscoped key would briefly
    /// display the previous chat's reply at the same index.
    scope: SharedString,
    /// Count of this conversation's reply parses currently in flight,
    /// shared with the pane so its scroll anchor can wait until landed
    /// parses have final heights.
    pending_parses: Rc<Cell<usize>>,
    source: SharedString,
    palette: Palette,
}

/// Minimum spacing between parses while an append-only reply is streaming
/// in. Chunks arriving sooner keep showing the last parsed parts (with the
/// newest text held as the desired source) until the interval elapses,
/// which bounds background parse work to roughly one parse per 60ms
/// instead of one per token.
const REPARSE_INTERVAL: Duration = Duration::from_millis(60);

/// Committed prefix blocks of one displayed parse: the `ReplyPart`s for
/// `source[..prefix_len]` of the source they were parsed from, kept so the
/// next append-only parse only re-parses the text after `prefix_len`. The
/// formula count/area already charged against the per-reply budgets travel
/// with the parts, so a trailing re-parse cannot re-spend them.
#[derive(Clone)]
struct CommittedReply {
    color: u32,
    prefix_len: usize,
    parts: Vec<ReplyPart>,
    formulas: usize,
    area_used: f32,
    has_definitions: bool,
}

impl CommittedReply {
    fn empty(color: u32) -> Self {
        Self {
            color,
            prefix_len: 0,
            parts: Vec::new(),
            formulas: 0,
            area_used: 0.,
            has_definitions: false,
        }
    }
}

/// One finished background parse: the parts to display plus the committed
/// prefix the next incremental parse may reuse.
struct ParsedReply {
    parts: Arc<[ReplyPart]>,
    committed: CommittedReply,
}

struct ReplyState {
    /// Source text the current `parts` were parsed from.
    source: SharedString,
    /// Latest source handed to this state, whether or not it has been
    /// parsed into `source` yet. `generation` version-stamps it.
    desired_source: SharedString,
    desired_color: u32,
    color: u32,
    parts: Arc<[ReplyPart]>,
    committed: CommittedReply,
    last_parse: Option<Instant>,
    /// Bumped whenever the desired source/color changes. A background
    /// parse carries the generation it started at and is discarded when
    /// it lands superseded.
    generation: u64,
    /// Generation of the background parse currently in flight, or 0.
    parse_generation: u64,
    /// Conversation-wide count of in-flight reply parses (shared with
    /// the pane's scroll anchor, which must not measure heights while
    /// a parse that could change them is still running).
    pending_parses: Rc<Cell<usize>>,
    parse_task: Option<Task<()>>,
    /// The single outstanding timer that starts the throttled re-parse
    /// once the interval elapses. Dropping it cancels the timer.
    reparse_task: Option<Task<()>>,
}

impl Drop for ReplyState {
    fn drop(&mut self) {
        // An in-flight parse whose state is unmounted (pane collapsed,
        // chat switched, row virtualized away) is cancelled with its
        // task before `install_parse` can run; release its
        // pending-parse count so the pane's scroll anchor is not
        // blocked forever.
        if self.parse_generation != 0 {
            self.pending_parses
                .set(self.pending_parses.get().saturating_sub(1));
        }
    }
}

// Cloning a part only bumps `Arc`s and `SharedString`s: inline paragraphs and
// containers are shared, and formula images share their GPU texture. Frame
// rendering iterates `&ReplyPart` instead of cloning the parts tree.
#[derive(Clone)]
enum ReplyPart {
    Markdown(SharedString),
    Inline(Arc<inline_math::Paragraph>),
    Container(Arc<math_containers::Container>),
    Formula {
        source: SharedString,
        image: math_image::MathImage,
    },
}

/// What `plan_refresh`/`next_action` decided about the desired text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshAction {
    /// Already displaying it, or a parse for it is in flight (its
    /// completion re-decides).
    None,
    /// Parse the desired text now, on the background executor.
    Start,
    /// A streaming append inside `REPARSE_INTERVAL`: wait this long first.
    After(Duration),
}

impl ReplyState {
    /// Blank state for the UI thread: nothing parsed yet, so the first
    /// `refresh` schedules a background parse and this frame shows no
    /// parts instead of blocking on Markdown/KaTeX work.
    fn empty(color: u32, pending_parses: Rc<Cell<usize>>) -> Self {
        Self {
            source: "".into(),
            desired_source: "".into(),
            desired_color: color,
            color,
            parts: Vec::<ReplyPart>::new().into(),
            committed: CommittedReply::empty(color),
            last_parse: None,
            generation: 0,
            parse_generation: 0,
            pending_parses,
            parse_task: None,
            reparse_task: None,
        }
    }

    #[cfg(test)]
    fn new(source: SharedString, color: u32) -> Self {
        Self::parse(source, color, Instant::now())
    }

    /// Synchronous parse used by tests: parses through `parse_reply`, so
    /// a synchronously built state carries the same committed prefix a
    /// landed background parse would.
    #[cfg(test)]
    fn parse(source: SharedString, color: u32, now: Instant) -> Self {
        let parsed = parse_reply(&source, color, "", &CommittedReply::empty(color));
        Self {
            source: source.clone(),
            desired_source: source,
            desired_color: color,
            color,
            parts: parsed.parts,
            committed: parsed.committed,
            last_parse: Some(now),
            generation: 0,
            parse_generation: 0,
            pending_parses: Rc::new(Cell::new(0)),
            parse_task: None,
            reparse_task: None,
        }
    }

    /// Adopts `source` as the desired text and acts on the decision:
    /// start a background parse now, or arm the single re-parse timer for
    /// a throttled streaming append. The previously parsed parts stay on
    /// screen until a background parse lands. Non-append replacements (a
    /// different conversation at this index, an edit) and colour changes
    /// always start immediately.
    fn refresh(&mut self, source: SharedString, color: u32, now: Instant, cx: &mut Context<Self>) {
        match self.plan_refresh(source, color, now) {
            RefreshAction::None => {}
            RefreshAction::Start => self.start_parse(cx),
            RefreshAction::After(wait) => self.schedule_reparse(cx, wait),
        }
    }

    /// Records the desired source/colour (bumping `generation` on any
    /// change, which supersedes an in-flight parse) and decides what to
    /// do about it. A colour change invalidates the committed prefix and
    /// cancels any throttle timer, since committed formula rasters were
    /// rendered in the old colour.
    fn plan_refresh(&mut self, source: SharedString, color: u32, now: Instant) -> RefreshAction {
        if source != self.desired_source || color != self.desired_color {
            self.desired_source = source;
            self.desired_color = color;
            self.generation = self.generation.wrapping_add(1);
            if color != self.color {
                self.committed = CommittedReply::empty(color);
                self.reparse_task = None;
            }
        }
        self.next_action(now)
    }

    /// The decision for the currently desired text: nothing while a parse
    /// is in flight (its completion re-decides), nothing when it is
    /// already displayed, a throttled wait for streaming appends inside
    /// the interval, and an immediate background parse otherwise.
    fn next_action(&mut self, now: Instant) -> RefreshAction {
        if self.parse_generation != 0 {
            return RefreshAction::None;
        }
        if self.desired_source == self.source && self.desired_color == self.color {
            return RefreshAction::None;
        }
        if self.desired_color != self.color {
            return RefreshAction::Start;
        }
        let streaming_append =
            self.last_parse.is_some() && self.desired_source.starts_with(self.source.as_ref());
        if streaming_append {
            let elapsed = now.saturating_duration_since(self.last_parse.expect("checked above"));
            if elapsed < REPARSE_INTERVAL {
                return RefreshAction::After(REPARSE_INTERVAL - elapsed);
            }
        }
        RefreshAction::Start
    }

    /// Points this state at the conversation's current pending-parse
    /// counter. `show_history` allocates a fresh counter per shown
    /// conversation, but keyed-state reuse can hand back this entity
    /// (same conversation scope and index) with the old counter still
    /// installed; an in-flight parse's count transfers to the new
    /// counter so the pane's scroll anchor keeps waiting for it.
    fn adopt_pending_parses(&mut self, pending_parses: Rc<Cell<usize>>) {
        if Rc::ptr_eq(&self.pending_parses, &pending_parses) {
            return;
        }
        if self.parse_generation != 0 {
            self.pending_parses
                .set(self.pending_parses.get().saturating_sub(1));
            pending_parses.set(pending_parses.get() + 1);
        }
        self.pending_parses = pending_parses;
    }

    /// Starts the one background parse of the desired text. Markdown and
    /// KaTeX work runs on `cx.background_executor()`; the displayed parts
    /// are untouched until it lands. The snapshot carries the committed
    /// prefix of the currently displayed source, so an append-only reply
    /// only re-parses its uncommitted tail.
    fn start_parse(&mut self, cx: &mut Context<Self>) {
        if self.parse_generation != 0 {
            return;
        }
        let generation = self.generation;
        let source = self.desired_source.clone();
        let color = self.desired_color;
        let base = self.source.clone();
        let committed = self.committed.clone();
        let executor = cx.background_executor().clone();
        self.parse_generation = generation;
        self.pending_parses.set(self.pending_parses.get() + 1);
        let worker = executor.spawn(async move {
            let parsed = parse_reply(&source, color, &base, &committed);
            (source, color, parsed)
        });
        self.parse_task = Some(cx.spawn(async move |state, cx| {
            let (source, color, parsed) = worker.await;
            let _ = state.update(cx, |state, cx| {
                let now = cx.background_executor().now();
                state.finish_parse(generation, source, color, parsed, now, cx);
            });
        }));
    }

    /// Handles a landed background parse on the UI thread. A parse whose
    /// generation was superseded while it ran may still publish as an
    /// intermediate result (see `install_parse`); otherwise it is
    /// discarded and the newest desired text is kicked off (respecting
    /// the throttle) instead of waiting for a later frame. Either way the
    /// state notifies so the owning reply re-renders once.
    fn finish_parse(
        &mut self,
        generation: u64,
        source: SharedString,
        color: u32,
        parsed: ParsedReply,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let _ = self.install_parse(generation, source, color, parsed, now);
        // Re-decide either way: after a discarded result the newest
        // desired text gets kicked off here, and after an intermediate
        // publish the still-pending tail is scheduled (throttled) — a
        // current-generation install simply decides `None`.
        match self.next_action(now) {
            RefreshAction::Start => self.start_parse(cx),
            RefreshAction::After(wait) => self.schedule_reparse(cx, wait),
            RefreshAction::None => {}
        }
        cx.notify();
    }

    /// Installs a finished parse, replacing the displayed parts (and
    /// thereby releasing the previous parts' formula textures to the
    /// cache's exclusive-drop queue). Returns whether it was installed.
    ///
    /// The current generation installs as itself. A superseded snapshot
    /// also installs — as an intermediate publish — when it strictly
    /// advances the displayed text, is a prefix of the desired text, and
    /// was rendered in the desired colour: a stream arriving faster than
    /// parses finish then keeps advancing (and its committed prefix
    /// keeps growing) instead of staying frozen until it pauses. Any
    /// other stale result (a replacement, an edit, a colour change) is
    /// discarded; `finish_parse` kicks off the newest desired text.
    fn install_parse(
        &mut self,
        generation: u64,
        source: SharedString,
        color: u32,
        parsed: ParsedReply,
        now: Instant,
    ) -> bool {
        if generation == self.parse_generation {
            self.parse_generation = 0;
            self.parse_task = None;
            self.pending_parses
                .set(self.pending_parses.get().saturating_sub(1));
        }
        let current = generation == self.generation
            && source == self.desired_source
            && color == self.desired_color;
        let advances = color == self.desired_color
            && source != self.source
            && source.starts_with(self.source.as_ref())
            && self.desired_source.starts_with(source.as_ref());
        if !current && !advances {
            return false;
        }
        self.parts = parsed.parts;
        self.source = source;
        self.color = color;
        self.committed = parsed.committed;
        self.last_parse = Some(now);
        true
    }

    /// Schedules the one outstanding re-parse timer for a throttled
    /// streaming append. Later chunks reuse the same timer (its deadline
    /// cannot move: `last_parse` is unchanged while throttled). At expiry
    /// the timer clears itself and starts the background parse of the
    /// newest desired text.
    fn schedule_reparse(&mut self, cx: &mut Context<Self>, wait: Duration) {
        if self.reparse_task.is_some() {
            return;
        }
        let executor = cx.background_executor().clone();
        let timer = executor.timer(wait);
        self.reparse_task = Some(cx.spawn(async move |state, cx| {
            timer.await;
            let _ = state.update(cx, |state, cx| {
                state.reparse_task = None;
                let now = executor.now();
                match state.next_action(now) {
                    RefreshAction::Start => state.start_parse(cx),
                    RefreshAction::After(wait) => state.schedule_reparse(cx, wait),
                    RefreshAction::None => {}
                }
            });
        }));
    }
}

impl RenderOnce for AssistantReply {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(
            SharedString::from(format!("assistant-format/{}/{}", self.scope, self.index)),
            cx,
            |_, _| ReplyState::empty(self.palette.text, self.pending_parses.clone()),
        );
        state.update(cx, |state, cx| {
            state.adopt_pending_parses(self.pending_parses.clone());
            let now = cx.background_executor().now();
            // Never parse here: `refresh` only records the desired text
            // and starts (or throttles) a background parse. Until it lands
            // the previously parsed parts below stay on screen.
            state.refresh(self.source.clone(), self.palette.text, now, cx);
        });
        // Release GPU textures of math images evicted from the shared cache
        // while a background parse was running (or by an earlier update on
        // this thread) once no visible reply part references them anymore.
        for image in math_image::take_exclusive_pending_image_drops() {
            let _ = window.drop_image(image);
        }
        let palette = self.palette;
        let mut code = div()
            .p(px(12.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.canvas))
            .font_family(monospace_font())
            .text_size(px(13.));
        let style = TextViewStyle {
            paragraph_gap: rems(px(9.75) / window.rem_size()),
            heading_base_font_size: px(13.),
            highlight_theme: cx.theme().highlight_theme.clone(),
            code_block: Styled::style(&mut code).clone(),
            is_dark: cx.theme().is_dark(),
            ..TextViewStyle::default()
        };
        // TextView keeps each Markdown fragment selectable. The keyed reply state
        // retains its rendered formula images across unrelated frame updates;
        // cloning its `Arc<[ReplyPart]>` here is a refcount bump, not a copy
        // of the parts tree.
        let parts = state.read(cx).parts.clone();
        div()
            .id(("assistant-reply", self.index))
            .flex()
            .flex_col()
            .gap(px(10.))
            .children(ReplyLayout { palette, style }.elements(
                &parts,
                &format!("assistant/{}/{}", self.scope, self.index),
                0,
                window,
                cx,
            ))
    }
}

struct ReplyLayout {
    palette: Palette,
    style: TextViewStyle,
}

impl ReplyLayout {
    fn elements(
        &self,
        parts: &[ReplyPart],
        scope: &str,
        list_depth: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<gpui::AnyElement> {
        parts
            .iter()
            .enumerate()
            .map(|(part, content)| {
                let id = SharedString::from(format!("{scope}/{part}"));
                match content {
                    ReplyPart::Markdown(markup) => {
                        let mut code = div()
                            .font_family(monospace_font())
                            .bg(gpui::transparent_black())
                            .p_0()
                            .rounded(px(0.));
                        TextView::markdown(id, markup.clone())
                            .style(self.style.clone())
                            .inline_code_style(Styled::style(&mut code).clone())
                            .selectable(true)
                            .text_size(REPLY_FONT_SIZE)
                            .line_height(REPLY_LINE_HEIGHT)
                            .into_any_element()
                    }
                    ReplyPart::Inline(paragraph) => paragraph.element(id, self.palette, window, cx),
                    ReplyPart::Container(container) => {
                        container.element(id, self, list_depth, window, cx)
                    }
                    ReplyPart::Formula { source, image } => {
                        let source = source.clone();
                        div()
                            .id(id)
                            .role(gpui::Role::Math)
                            .aria_label(source.clone())
                            .debug_selector(move || format!("assistant-formula-{part}"))
                            .w_full()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(self.palette.border))
                            .bg(rgb(self.palette.surface))
                            .px(px(16.))
                            .py(px(12.))
                            .overflow_x_scroll()
                            .flex()
                            .child(
                                img(image.image.clone())
                                    .flex_none()
                                    .w(image.width)
                                    .h(image.height)
                                    .mx_auto(),
                            )
                            .tooltip(move |window, cx| {
                                Tooltip::new(source.clone()).build(window, cx)
                            })
                            .into_any_element()
                    }
                }
            })
            .collect()
    }
}

/// Per-reply safety budgets. They apply identically to cache hits and fresh
/// rasters: a reply never displays more than this many formulas, or this
/// much total formula area, no matter what the shared cache already holds.
const MAX_FORMULAS_PER_REPLY: usize = 32;
const MAX_FORMULA_AREA_PER_REPLY: f32 = 256. * 1024.;
const MATH_FONT_SIZE: f64 = 13.0;

pub(super) struct ReplyMath {
    color: u32,
    remaining_formulas: usize,
    remaining_area: f32,
}

impl ReplyMath {
    fn new(color: u32) -> Self {
        Self {
            color,
            remaining_formulas: MAX_FORMULAS_PER_REPLY,
            remaining_area: MAX_FORMULA_AREA_PER_REPLY,
        }
    }

    fn render(&mut self, tex: &str, display: bool) -> Option<math_image::MathImage> {
        if self.remaining_formulas == 0 || tex.is_empty() || tex.len() > 2048 {
            return None;
        }
        // Shared context + LRU cache inside `math_image`: formulas already
        // rendered by an earlier parse of this (streaming) reply are reused
        // instead of being laid out and rasterized again. The budgets below
        // are still charged for a hit.
        let image = math_image::render_cached(tex, display, MATH_FONT_SIZE, self.color)?;
        let area = f32::from(image.width) * f32::from(image.height);
        if area > self.remaining_area {
            return None;
        }
        self.remaining_area -= area;
        self.remaining_formulas -= 1;
        Some(image)
    }
}

fn reply_parts(markup: &str, color: u32) -> Vec<ReplyPart> {
    reply_parts_with_math(markup, &mut ReplyMath::new(color))
}

/// Full parse of `source` (sanitize, then split into parts), committing
/// nothing: the next parse cannot reuse any prefix, because a later
/// append could change how these parts were assembled (a definition
/// arriving at the end, unsafe nodes being removed, ...).
fn parse_reply_full(source: &str, color: u32) -> ParsedReply {
    let parts: Arc<[ReplyPart]> = match safe_markdown(source) {
        Some(markup) => reply_parts(&markup, color).into(),
        None => vec![ReplyPart::Markdown(literal_markdown(source).into())].into(),
    };
    ParsedReply {
        parts,
        committed: CommittedReply::empty(color),
    }
}

/// Parse `source` for the background executor. `base` is the source the
/// `committed` prefix was parsed from; when `source` is an append of
/// `base`, only the text after the committed prefix is re-parsed: the
/// source is split at its last stable top-level block boundary (a blank
/// line outside fenced code and display math), the blocks before it join
/// the committed cache, and only the trailing active block is parsed
/// fresh — with the per-reply formula/area budgets already charged for
/// the committed blocks. Anything that could make the joined parts
/// differ from a full parse (a link definition in the new text, a
/// reference to a definition in the committed prefix, unsafe markup in
/// the suffix, a colour change) falls back to `parse_reply_full`.
fn parse_reply(source: &str, color: u32, base: &str, committed: &CommittedReply) -> ParsedReply {
    let applicable = committed.color == color
        && source.starts_with(base)
        && committed.prefix_len <= base.len()
        && base.is_char_boundary(committed.prefix_len);
    if !applicable {
        return parse_reply_full(source, color);
    }
    let suffix = &source[committed.prefix_len..];
    if contains_definition(suffix) || (committed.has_definitions && suffix.contains('[')) {
        return parse_reply_full(source, color);
    }
    // The committed prefix (a prefix of `base`) was already verified
    // unchanged by the parse that committed it, and the suffix starts at
    // a blank-line boundary, so its blocks are the same blocks it has in
    // the full text. Requiring the suffix itself to be safe unchanged
    // therefore keeps the whole source safe; anything needing removals
    // is left to the full parse.
    if !matches!(safe_markdown(suffix), Some(Cow::Borrowed(_))) {
        return parse_reply_full(source, color);
    }
    let split = stable_block_boundary(suffix).unwrap_or(0);
    let mut math = ReplyMath::new(color);
    math.remaining_formulas = math.remaining_formulas.saturating_sub(committed.formulas);
    math.remaining_area = (math.remaining_area - committed.area_used).max(0.);
    let mut committed_parts = committed.parts.clone();
    let mut committed_len = committed.prefix_len;
    let mut has_definitions = committed.has_definitions;
    if split > 0 {
        let middle = &suffix[..split];
        if !middle.trim().is_empty() {
            let middle_parts = reply_parts_with_math(middle, &mut math);
            append_leading_separator(&mut committed_parts, middle, &middle_parts);
            committed_parts.extend(middle_parts);
            committed_parts = coalesce_markdown_parts(committed_parts);
            // The split sits before the last committed line's terminator,
            // which a following fragment would include in a full parse.
            // A display formula's match already consumed that terminator,
            // so when the committed prefix ends in one, the terminator
            // belongs to the prefix side of the join instead.
            if matches!(committed_parts.last(), Some(ReplyPart::Formula { .. })) {
                committed_len += split;
                let rest = &source[committed_len..];
                if rest.starts_with("\r\n") {
                    committed_len += 2;
                } else if rest.starts_with('\n') {
                    committed_len += 1;
                }
            } else {
                committed_len += split;
            }
        } else {
            committed_len += split;
        }
        has_definitions = has_definitions || contains_definition(middle);
    }
    // Budget consumed by the committed blocks alone, captured before the
    // trailing parse spends more: the next incremental parse re-parses
    // the trailing text and must not be charged for it twice.
    let committed_formulas = MAX_FORMULAS_PER_REPLY - math.remaining_formulas;
    let committed_area_used = MAX_FORMULA_AREA_PER_REPLY - math.remaining_area;
    let trailing = &source[committed_len..];
    if committed_formulas > 0 || committed_area_used > 0. {
        // A full parse charges each display formula before the inline
        // formulas in the segment preceding it, while an incremental
        // parse has already charged the committed blocks. When the
        // budgets would bind either way, the two orders can spend them
        // on different formulas — fall back to the full parse then.
        let (display_count, display_area) = trailing_display_charges(trailing, color);
        if display_count > 0
            && (committed_formulas + display_count > MAX_FORMULAS_PER_REPLY
                || committed_area_used + display_area > MAX_FORMULA_AREA_PER_REPLY)
        {
            return parse_reply_full(source, color);
        }
    }
    let mut parts = committed_parts.clone();
    if !trailing.trim().is_empty() {
        let trailing_parts = reply_parts_with_math(trailing, &mut math);
        append_leading_separator(&mut parts, trailing, &trailing_parts);
        parts.extend(trailing_parts);
    } else if let Some(ReplyPart::Markdown(last)) = parts.last_mut() {
        // A whitespace-only tail belongs to the final fragment a full
        // parse would produce, when that fragment is Markdown; after any
        // other part a full parse drops it as an empty fragment.
        *last = format!("{last}{trailing}").into();
    }
    let parts = coalesce_markdown_parts(parts);
    if parts.is_empty() {
        // Whitespace-only source: the full parse's single literal part is
        // the display, not no parts at all.
        return parse_reply_full(source, color);
    }
    ParsedReply {
        parts: parts.into(),
        committed: CommittedReply {
            color,
            prefix_len: committed_len,
            parts: committed_parts,
            formulas: committed_formulas,
            area_used: committed_area_used,
            has_definitions,
        },
    }
}

/// Attaches a following segment's leading separator whitespace to the
/// last part of `parts` when that part is Markdown and the segment does
/// not start with a Markdown part of its own. A segment parsed on its
/// own drops that whitespace as an empty fragment before its first
/// formula/inline/container part, but a full parse attaches it to the
/// preceding fragment — which is the Markdown part ending `parts`. (When
/// the segment starts with Markdown, the separator is already at its
/// head and coalescing carries it over.)
fn append_leading_separator(parts: &mut [ReplyPart], segment: &str, segment_parts: &[ReplyPart]) {
    if matches!(segment_parts.first(), Some(ReplyPart::Markdown(_))) {
        return;
    }
    if let Some(ReplyPart::Markdown(last)) = parts.last_mut() {
        let separator = &segment[..segment.len() - segment.trim_start().len()];
        *last = format!("{last}{separator}").into();
    }
}

/// Joins adjacent Markdown parts into one. Parsing a prefix and a
/// trailing block separately can leave two Markdown parts back to back
/// where a full parse has a single fragment spanning the join; merging
/// them restores the full parse's exact part sequence. A full parse
/// never produces adjacent Markdown parts, so this is a no-op for input
/// that was already a single parse's output.
fn coalesce_markdown_parts(parts: Vec<ReplyPart>) -> Vec<ReplyPart> {
    let mut out: Vec<ReplyPart> = Vec::with_capacity(parts.len());
    for part in parts {
        if let ReplyPart::Markdown(text) = &part
            && let Some(ReplyPart::Markdown(previous)) = out.last_mut()
        {
            *previous = format!("{previous}{text}").into();
            continue;
        }
        out.push(part);
    }
    out
}

/// Byte index in `text` of the last stable top-level block boundary: the
/// end of the last finished block line before a blank line that is
/// outside any fenced code block or display-math block, not inside a
/// blockquote continuation, and not before an indented continuation of a
/// list item. The separator whitespace after that index belongs to the
/// trailing side, so a fragment rebuilt from the trailing text carries
/// exactly the leading whitespace a full parse would give it. Text
/// before the boundary is finished blocks an append cannot extend; text
/// after it is the active block still being streamed.
fn stable_block_boundary(text: &str) -> Option<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum DisplayKind {
        Dollar,
        Bracket,
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut display: Option<DisplayKind> = None;
    let mut last: Option<usize> = None;
    // (split index, block-is-list, block-is-quote) at the latest blank line.
    let mut pending: Option<(usize, bool, bool)> = None;
    let mut block_is_list = false;
    let mut block_is_quote = false;
    let mut block_has_content = false;
    // Length of the line terminator of the most recent content line.
    let mut prev_terminator = 0;
    let mut offset = 0;
    for chunk in text.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let chunk_start = offset;
        offset += chunk.len();
        if line.trim().is_empty() {
            if fence.is_none() && display.is_none() {
                match pending {
                    // Repeated blank lines terminate the same block: the
                    // first blank line already fixed the boundary.
                    Some(_) => {}
                    // Leading blank lines terminate no block, so they are
                    // not a boundary an append could have stabilized.
                    None if block_has_content => {
                        let split = chunk_start.saturating_sub(prev_terminator);
                        pending = Some((split, block_is_list, block_is_quote))
                    }
                    None => {}
                }
                block_is_list = false;
                block_is_quote = false;
                block_has_content = false;
            }
            continue;
        }
        if let Some((split, is_list, is_quote)) = pending.take() {
            let indented = matches!(line.as_bytes().first(), Some(b' ' | b'\t'));
            let spaces = line.bytes().take_while(|&byte| byte == b' ').count();
            let next_is_quote = spaces <= 3 && line[spaces..].starts_with('>');
            // A list item after a blank line continues the same (loose)
            // list; committing before it would split one list into two.
            let next_is_list = spaces <= 3 && is_list_marker(line[spaces..].trim_end());
            if indented && is_list {
                // An indented continuation paragraph belongs to the
                // list item above: restore the flag the blank line
                // cleared so the next blank line still records this
                // block as a list.
                block_is_list = true;
            }
            if !(indented && is_list) && !(next_is_quote && is_quote) && !(next_is_list && is_list)
            {
                last = Some(split);
            }
        }
        let spaces = line.bytes().take_while(|&byte| byte == b' ').count();
        let top_level = spaces <= 3 && line.as_bytes().get(spaces) != Some(&b'\t');
        let trimmed = &line[spaces..];
        let in_fence = fence.is_some();
        if let Some((fence_char, fence_len)) = fence {
            let run = trimmed
                .bytes()
                .take_while(|&byte| byte == fence_char)
                .count();
            if top_level && run >= fence_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
        } else if display.is_none() && top_level {
            let first = trimmed.as_bytes()[0];
            if first == b'`' || first == b'~' {
                let run = trimmed.bytes().take_while(|&byte| byte == first).count();
                if run >= 3 {
                    fence = Some((first, run));
                }
            }
        }
        if !in_fence && fence.is_none() {
            match display {
                Some(DisplayKind::Dollar) if line.contains("$$") => display = None,
                Some(DisplayKind::Bracket) if line.contains(r"\]") => display = None,
                Some(_) => {}
                None if top_level && trimmed.starts_with("$$") => {
                    if trimmed.match_indices("$$").count() == 1 {
                        display = Some(DisplayKind::Dollar);
                    }
                }
                None if top_level
                    && trimmed.starts_with(r"\[")
                    && !trimmed[2..].contains(r"\]") =>
                {
                    display = Some(DisplayKind::Bracket);
                }
                None => {}
            }
        }
        if top_level {
            if trimmed.starts_with('>') {
                block_is_quote = true;
            }
            if is_list_marker(trimmed) {
                block_is_list = true;
            }
        }
        block_has_content = true;
        prev_terminator = chunk.len() - line.len();
    }
    match pending {
        Some((split, false, false)) => Some(split),
        _ => last,
    }
}

/// Whether a line is a bulleted or numbered list marker.
fn is_list_marker(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    let follows = |index: usize| matches!(bytes.get(index), None | Some(b' ' | b'\t'));
    match bytes.first() {
        Some(b'-' | b'*' | b'+') => follows(1),
        Some(byte) if byte.is_ascii_digit() => {
            let digits = bytes
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            matches!(bytes.get(digits), Some(b'.' | b')')) && follows(digits + 1)
        }
        _ => false,
    }
}

/// Whether `text` contains a link or footnote definition anywhere in
/// its syntax tree — including definitions nested in lists and
/// blockquotes, which a line scan would miss. A definition in new text
/// can change how earlier reference-style links render (and, once
/// fragments are coalesced into one, what a later definition resolves
/// to), so its presence always forces a full re-parse.
fn contains_definition(text: &str) -> bool {
    let Ok(root) = ::markdown::to_mdast(text, &ParseOptions::gfm()) else {
        return true;
    };
    nodes(&root).any(|node| matches!(node, Node::Definition(_) | Node::FootnoteDefinition(_)))
}

/// Formula count/area the display formulas in `text` would charge
/// against a fresh budget, measured through the shared cache (so the
/// renders are reused by the parse that follows). Used to detect when
/// splitting would change which formulas fit the per-reply budgets.
fn trailing_display_charges(text: &str, color: u32) -> (usize, f32) {
    static DISPLAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ms)^(?:\$\$(.+?)\$\$|\\\[(.+?)\\\])(?:\r?\n|\z)")
            .expect("valid display math pattern")
    });
    let mut count = 0;
    let mut area = 0.;
    for captures in DISPLAY.captures_iter(text) {
        let tex = captures
            .get(1)
            .or_else(|| captures.get(2))
            .expect("display formula body")
            .as_str()
            .trim();
        if tex.is_empty() || tex.len() > 2048 {
            continue;
        }
        if let Some(image) = math_image::render_cached(tex, true, MATH_FONT_SIZE, color) {
            count += 1;
            area += f32::from(image.width) * f32::from(image.height);
        }
    }
    (count, area)
}

fn contains_math_delimiter(markup: &str) -> bool {
    markup.contains('$') || markup.contains(r"\[") || markup.contains(r"\(")
}

fn reply_parts_with_math(markup: &str, math: &mut ReplyMath) -> Vec<ReplyPart> {
    static DISPLAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ms)^(?:\$\$(.+?)\$\$|\\\[(.+?)\\\])(?:\r?\n|\z)")
            .expect("valid display math pattern")
    });
    if math.remaining_formulas == 0 || !contains_math_delimiter(markup) {
        return vec![ReplyPart::Markdown(markup.to_owned().into())];
    }
    let Ok(root) = ::markdown::to_mdast(markup, &ParseOptions::gfm()) else {
        return vec![ReplyPart::Markdown(markup.to_owned().into())];
    };
    let protected: Vec<_> = nodes(&root)
        .filter(|node| {
            matches!(
                node,
                Node::Code(_)
                    | Node::InlineCode(_)
                    | Node::List(_)
                    | Node::Blockquote(_)
                    | Node::Link(_)
                    | Node::Definition(_)
                    | Node::FootnoteDefinition(_)
            )
        })
        .filter_map(span)
        .collect();
    let definitions: Vec<_> = root
        .children()
        .into_iter()
        .flatten()
        .filter(|node| matches!(node, Node::Definition(_)))
        .filter_map(span)
        .collect();
    let urls: HashMap<_, _> = nodes(&root)
        .filter_map(|node| {
            let Node::Definition(definition) = node else {
                return None;
            };
            safe_link(&definition.url).then(|| {
                (
                    definition.identifier.as_str(),
                    SharedString::from(definition.url.clone()),
                )
            })
        })
        .collect();
    let fragment = |range: Range<usize>| {
        let mut text = markup[range.clone()].to_owned();
        for definition in &definitions {
            if definition.start < range.start || definition.end > range.end {
                text.push_str("\n\n");
                text.push_str(&markup[definition.clone()]);
            }
        }
        let text = match safe_markdown(&text) {
            Some(Cow::Borrowed(_)) => text,
            Some(Cow::Owned(clean)) => clean,
            None => literal_markdown(&text),
        };
        ReplyPart::Markdown(text.into())
    };
    let references: Vec<_> = definitions
        .iter()
        .map(|range| &markup[range.clone()])
        .collect();
    let append_fragment =
        |parts: &mut Vec<ReplyPart>, range: Range<usize>, math: &mut ReplyMath| {
            let mut start = range.start;
            for block in root.children().into_iter().flatten() {
                let Some(block_range) = span(block) else {
                    continue;
                };
                if block_range.start < start || block_range.end > range.end {
                    continue;
                }
                let content = match block {
                    Node::Paragraph(_) => inline_math::paragraph(markup, block, &urls, math)
                        .map(|paragraph| ReplyPart::Inline(Arc::new(paragraph))),
                    Node::List(_) | Node::Blockquote(_) => {
                        math_containers::parse(markup, block, &references, math)
                            .map(|container| ReplyPart::Container(Arc::new(container)))
                    }
                    _ => None,
                };
                let Some(content) = content else {
                    continue;
                };
                if !markup[start..block_range.start].trim().is_empty() {
                    parts.push(fragment(start..block_range.start));
                }
                parts.push(content);
                start = block_range.end;
            }
            if !markup[start..range.end].trim().is_empty() {
                parts.push(fragment(start..range.end));
            }
        };
    let mut parts = Vec::new();
    let mut start = 0;
    for captures in DISPLAY.captures_iter(markup).take(MAX_FORMULAS_PER_REPLY) {
        let matched = captures.get(0).expect("whole display match");
        if protected
            .iter()
            .any(|range| range.contains(&matched.start()))
        {
            continue;
        }
        let tex = captures
            .get(1)
            .or_else(|| captures.get(2))
            .expect("display formula body")
            .as_str()
            .trim();
        let Some(image) = math.render(tex, true) else {
            continue;
        };
        append_fragment(&mut parts, start..matched.start(), math);
        parts.push(ReplyPart::Formula {
            source: tex.to_owned().into(),
            image,
        });
        start = matched.end();
    }
    append_fragment(&mut parts, start..markup.len(), math);
    if parts.is_empty() {
        parts.push(ReplyPart::Markdown(markup.to_owned().into()));
    }
    parts
}

fn safe_markdown(source: &str) -> Option<Cow<'_, str>> {
    // TextView uses GFM with the same parser. Inspect its syntax tree instead of
    // searching raw text, where links and HTML may appear in literal code spans.
    let options = ParseOptions::gfm();
    let root = ::markdown::to_mdast(source, &options).ok()?;
    let mut definitions = HashMap::new();
    for node in nodes(&root) {
        if let Node::Definition(definition) = node {
            definitions
                .entry(definition.identifier.as_str())
                .or_insert_with(|| safe_link(&definition.url));
        }
    }

    let mut removals = Vec::new();
    for node in nodes(&root) {
        match node {
            Node::Link(link) if !safe_link(&link.url) => {
                remove_link_destination(node, &mut removals)?;
            }
            Node::LinkReference(link)
                if definitions.get(link.identifier.as_str()) == Some(&false) =>
            {
                remove_link_destination(node, &mut removals)?;
            }
            node if !safe_node(node) => removals.push(span(node)?),
            _ => {}
        }
    }
    if removals.is_empty() {
        return Some(Cow::Borrowed(source));
    }

    removals.sort_unstable_by_key(|range| (range.start, range.end));
    let mut cleaned = String::with_capacity(source.len());
    let mut offset = 0;
    for range in removals {
        if range.end <= offset {
            continue;
        }
        source.get(range.clone())?;
        if range.start >= offset {
            cleaned.push_str(source.get(offset..range.start)?);
        }
        offset = range.end;
    }
    cleaned.push_str(source.get(offset..)?);

    // Removals can join tokens into a new image or link. Reparse the exact text
    // passed to the renderer and fall back to literal text if it is still unsafe.
    let verified = ::markdown::to_mdast(&cleaned, &options).ok()?;
    nodes(&verified)
        .all(safe_node)
        .then_some(Cow::Owned(cleaned))
}

fn safe_node(node: &Node) -> bool {
    match node {
        Node::Image(_) | Node::ImageReference(_) => false,
        Node::Html(html) => ["<br>", "<br/>", "<br />"]
            .into_iter()
            .any(|tag| html.value.trim().eq_ignore_ascii_case(tag)),
        Node::Link(link) => safe_link(&link.url),
        Node::Definition(definition) => safe_link(&definition.url),
        _ => true,
    }
}

fn safe_link(source: &str) -> bool {
    let Some((scheme, rest)) = source.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let is_web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
    is_web
        && !authority.is_empty()
        && !authority.contains('@')
        && !source.contains('\\')
        && !source
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && Url::parse(source).is_ok_and(|url| {
            url.has_host() && url.username().is_empty() && url.password().is_none()
        })
}

fn nodes(root: &Node) -> impl Iterator<Item = &Node> {
    let mut pending = vec![root];
    std::iter::from_fn(move || {
        let node = pending.pop()?;
        if let Some(children) = node.children() {
            pending.extend(children.iter().rev());
        }
        Some(node)
    })
}

fn span(node: &Node) -> Option<Range<usize>> {
    let location = node.position()?;
    Some(location.start.offset..location.end.offset)
}

fn remove_link_destination(node: &Node, removals: &mut Vec<Range<usize>>) -> Option<()> {
    let link = span(node)?;
    let children = node.children()?;
    let (Some(first), Some(last)) = (children.first(), children.last()) else {
        removals.push(link);
        return Some(());
    };
    let label_start = span(first)?.start;
    let label_end = span(last)?.end;
    if !(link.start <= label_start && label_start <= label_end && label_end <= link.end) {
        return None;
    }
    removals.push(link.start..label_start);
    removals.push(label_end..link.end);
    Some(())
}

fn literal_markdown(source: &str) -> String {
    // A fence longer than any in the source keeps every character literal,
    // including strings that the HTML parser or an autolink could reinterpret.
    let longest = source
        .as_bytes()
        .split(|&byte| byte != b'`')
        .map(<[u8]>::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{source}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_display_math_between_selectable_markdown_and_keeps_code_literal() {
        let source = "[Reference][paper]\n\n$$\n\\frac{1}{2}\n$$\n\n\\[x^2\\]\n\n```tex\n$$literal$$\n```\n\n[paper]: https://example.org/paper";
        let parts = reply_parts(source, 0x27272a);
        assert_eq!(parts.len(), 4);
        assert!(
            matches!(&parts[0], ReplyPart::Markdown(markup) if markup.contains("[paper]: https://example.org/paper"))
        );
        assert!(
            matches!(&parts[1], ReplyPart::Formula { source, image } if source.as_ref() == r"\frac{1}{2}" && image.height > px(0.))
        );
        assert!(matches!(&parts[2], ReplyPart::Formula { source, .. } if source.as_ref() == "x^2"));
        assert!(matches!(&parts[3], ReplyPart::Markdown(markup) if markup.contains("$$literal$$")));
    }

    #[test]
    fn recognizes_both_inline_delimiters_and_keeps_literal_code() {
        let source = "A **result** $x^2$ and \\(y_1\\) with `$literal$` and [a source][paper].\n\n[paper]: https://example.org/paper";
        let parts = reply_parts(source, 0x27272a);
        assert!(matches!(parts.first(), Some(ReplyPart::Inline(_))));
        assert!(matches!(
            reply_parts("`$literal$`", 0).as_slice(),
            [ReplyPart::Markdown(_)]
        ));
    }

    #[test]
    fn renders_nested_formulas_and_preserves_indented_code_and_references() {
        use math_containers::Container;

        let source = r"4. First $x^2$.
   Fits with \(y_1\).
   - Nested $z_2$.

   $$w^3$$

5. Read the [paper][source].

       $literal$

> **Quoted** $a_1$.
> With $b_2$.
>
> $$
> \frac{1}{2}
> $$

[source]: https://example.org/paper";
        let parts = reply_parts(source, 0x27272a);
        let [
            ReplyPart::Container(list),
            ReplyPart::Container(quote_container),
            ..,
        ] = parts.as_slice()
        else {
            panic!("expected the ordered list and quote")
        };
        let Container::List {
            start: Some(4),
            items,
            ..
        } = &**list
        else {
            panic!("expected the ordered list")
        };
        let Container::Quote(quote) = &**quote_container else {
            panic!("expected the quote")
        };
        let [first, second] = items.as_slice() else {
            panic!("expected two numbered items")
        };
        let [
            ReplyPart::Inline(line),
            ReplyPart::Container(nested),
            ReplyPart::Formula { source, .. },
            ..,
        ] = first.parts.as_slice()
        else {
            panic!("expected the inline paragraph, nested list, and display equation")
        };
        let Container::List { items, .. } = &**nested else {
            panic!("expected the nested list")
        };
        assert_eq!(line.formulas().collect::<Vec<_>>(), ["x^2", "y_1"]);
        assert_eq!(source.as_ref(), "w^3");
        assert!(
            matches!(items[0].parts.first(), Some(ReplyPart::Inline(line)) if line.formulas().eq(["z_2"]))
        );
        assert!(
            matches!(second.parts.as_slice(), [ReplyPart::Markdown(markup)] if markup.contains("    $literal$") && markup.contains("[source]: https://example.org/paper"))
        );
        assert!(
            matches!(quote.as_slice(), [ReplyPart::Inline(line), ReplyPart::Formula { source, .. }, ..] if line.formulas().eq(["a_1", "b_2"]) && source.as_ref() == r"\frac{1}{2}")
        );
    }

    #[test]
    fn preserves_safe_markdown_including_links_and_literal_code() {
        let source = "# Reply\n\n1. **Bold** and *italic*\n2. [Guide][guide]\n\n\
                      | Column | Value |\n| ------ | ----- |\n| Code | `<img>` |\n\n\
                      ```text\n[example](file:///tmp/demo)\n```\n\n\
                      <https://example.org/paper>\n\n[guide]: https://example.org/docs";
        assert_eq!(safe_markdown(source), Some(Cow::Borrowed(source)));
    }

    #[test]
    fn removes_images_and_unsafe_targets_without_erasing_link_labels() {
        let source = "Résumé [**saved file**](file:///notes.tex) and [paper][paper].\n\n\
                      <img src=\"file:///local.png\">\n\n\
                      ![remote](https://example.org/remote.png) ![reference][image]\n\n\
                      [email][mail] [account](https://name:pass@example.org)\n\n\
                      [paper]: https://example.org/paper\n\
                      [image]: https://example.org/image.png\n\
                      [mail]: mailto:someone@example.org";
        let safe = safe_markdown(source).expect("safe Markdown").into_owned();
        assert!(safe.contains("Résumé **saved file** and [paper][paper]."));
        assert!(safe.contains("email account"));
        assert!(!safe.contains("<img"));
        assert!(!safe.contains("!["));
        assert!(!safe.contains("file:"));
        assert!(!safe.contains("mailto:"));
        assert!(!safe.contains("name:pass"));
    }

    #[test]
    fn refuses_new_images_formed_by_rejoining_text() {
        let source = "![label]<!-- comment -->(https://example.org/image.png)";
        assert!(safe_markdown(source).is_none());
        let literal = format!("{source}\n```\n<img src=\"file:///notes.tex\">");
        let markup = literal_markdown(&literal);
        let root = ::markdown::to_mdast(&markup, &ParseOptions::gfm()).unwrap();
        assert!(matches!(
            root.children().unwrap().as_slice(),
            [Node::Code(code)] if code.value == literal
        ));
    }

    /// Structural fingerprint of parsed parts, including the identity of each
    /// formula's raster. Two renders compare equal only when every part --
    /// text, formula source, and GPU image -- is the same.
    fn part_signatures(parts: &[ReplyPart]) -> Vec<String> {
        parts
            .iter()
            .map(|part| match part {
                ReplyPart::Markdown(markup) => format!("markdown:{markup}"),
                ReplyPart::Inline(paragraph) => format!(
                    "inline:{}",
                    paragraph.formulas().collect::<Vec<_>>().join(",")
                ),
                ReplyPart::Container(container) => {
                    let nested = match &**container {
                        math_containers::Container::Quote(parts) => part_signatures(parts),
                        math_containers::Container::List { items, .. } => items
                            .iter()
                            .flat_map(|item| part_signatures(&item.parts))
                            .collect(),
                    };
                    format!("container:{}", nested.join("|"))
                }
                ReplyPart::Formula { source, image } => format!(
                    "formula:{source}:{:p}:{}x{}",
                    image.image,
                    f32::from(image.width),
                    f32::from(image.height)
                ),
            })
            .collect()
    }

    /// Like `part_signatures`, but without raster identity: used where
    /// the shared cache may legitimately evict and re-rasterize a formula
    /// between the two parses being compared (parallel tests share the
    /// process-wide cache).
    fn part_shape_signatures(parts: &[ReplyPart]) -> Vec<String> {
        parts
            .iter()
            .map(|part| match part {
                ReplyPart::Markdown(markup) => format!("markdown:{markup}"),
                ReplyPart::Inline(paragraph) => format!(
                    "inline:{}",
                    paragraph.formulas().collect::<Vec<_>>().join(",")
                ),
                ReplyPart::Container(container) => {
                    let nested = match &**container {
                        math_containers::Container::Quote(parts) => part_shape_signatures(parts),
                        math_containers::Container::List { items, .. } => items
                            .iter()
                            .flat_map(|item| part_shape_signatures(&item.parts))
                            .collect(),
                    };
                    format!("container:{}", nested.join("|"))
                }
                ReplyPart::Formula { source, image } => format!(
                    "formula:{source}:{}x{}",
                    f32::from(image.width),
                    f32::from(image.height)
                ),
            })
            .collect()
    }

    /// Serializes tests whose assertions observe the process-wide math
    /// cache (raster identity, exclusive-drop drains) against each other;
    /// other tests filling the cache concurrently could evict or drain
    /// the very entries these assertions are about.
    static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_cache_tests() -> std::sync::MutexGuard<'static, ()> {
        CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn cached_rendering_produces_identical_parts_and_reuses_rasters() {
        let _cache_guard = lock_cache_tests();
        let source = "Before $x_cached_identical^2$.\n\n$$\\frac{3}{2}$$\n\nAfter.";
        let first = reply_parts(source, 0x27272a);
        let second = reply_parts(source, 0x27272a);
        assert_eq!(part_signatures(&first), part_signatures(&second));
        // The display formula's raster is literally the same uploaded image.
        let raster = |parts: &[ReplyPart]| {
            parts.iter().find_map(|part| match part {
                ReplyPart::Formula { image, .. } => Some(image.image.clone()),
                _ => None,
            })
        };
        assert!(Arc::ptr_eq(
            &raster(&first).expect("display formula"),
            &raster(&second).expect("display formula")
        ));
    }

    #[test]
    fn eviction_does_not_drop_a_formula_still_visible_in_reply_state() {
        let _cache_guard = lock_cache_tests();
        let state = ReplyState::new("$$x_visible_eviction^2$$".into(), 0x27272a);
        let visible_ptr = state
            .parts
            .iter()
            .find_map(|part| match part {
                ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
                _ => None,
            })
            .expect("visible formula");
        // Push the visible formula out of the shared cache.
        for index in 0..(math_image::MAX_CACHED_MATH_IMAGES + 16) {
            math_image::render_cached(&format!("x_eviction_fill_{index}"), true, 13.0, 0x27272a)
                .expect("fill render");
        }
        let drops = math_image::take_exclusive_pending_image_drops();
        assert!(
            drops
                .iter()
                .all(|image| Arc::as_ptr(image) as usize != visible_ptr),
            "a still-visible formula's texture must survive cache eviction"
        );

        // Once the visible parts are dropped the evicted texture becomes
        // exclusively owned by the pending queue and is droppable.
        drop(state);
        let drops = math_image::take_exclusive_pending_image_drops();
        assert!(
            drops
                .iter()
                .any(|image| Arc::as_ptr(image) as usize == visible_ptr),
            "unreferenced evicted texture should be reported for dropping"
        );
    }

    #[test]
    fn streaming_append_is_throttled_and_then_matches_a_full_parse() {
        let _cache_guard = lock_cache_tests();
        let first_source = "First $x_throttled^2$.";
        let extended = format!("{first_source}\n\nSecond paragraph.");
        let mut state = ReplyState::new(first_source.into(), 0x27272a);
        let parsed_parts = state.parts.clone();
        let last_parse = state.last_parse.expect("initial parse landed");

        // A chunk arriving inside the interval keeps the parsed parts and
        // holds the new text as pending instead of re-parsing everything.
        let action = state.plan_refresh(
            extended.clone().into(),
            0x27272a,
            last_parse + Duration::from_millis(10),
        );
        assert_eq!(action, RefreshAction::After(Duration::from_millis(50)));
        assert!(Arc::ptr_eq(&state.parts, &parsed_parts));
        assert_eq!(&*state.desired_source, extended.as_str());

        // Once the interval elapses the pending text is due for a parse.
        let action = state.plan_refresh(
            extended.clone().into(),
            0x27272a,
            last_parse + REPARSE_INTERVAL + Duration::from_millis(1),
        );
        assert_eq!(action, RefreshAction::Start);

        // The background worker's result (simulated here) installs only
        // for the current generation and produces exactly the parts a
        // fresh full parse of the extended text yields.
        let generation = state.generation;
        state.parse_generation = generation;
        let parsed = parse_reply(&extended, 0x27272a, first_source, &state.committed.clone());
        let installed = state.install_parse(
            generation,
            extended.clone().into(),
            0x27272a,
            parsed,
            last_parse + REPARSE_INTERVAL + Duration::from_millis(2),
        );
        assert!(installed);
        assert_eq!(state.source, state.desired_source);
        let expected = reply_parts(&extended, 0x27272a);
        assert_eq!(part_signatures(&state.parts), part_signatures(&expected));

        // A colour change is never throttled and invalidates the
        // committed prefix (its rasters are in the old colour).
        let action = state.plan_refresh(
            extended.into(),
            0xffffff,
            state.last_parse.expect("parse landed") + Duration::from_millis(1),
        );
        assert_eq!(action, RefreshAction::Start);
        assert_eq!(state.desired_color, 0xffffff);
        assert_eq!(state.committed.prefix_len, 0);
        assert!(state.committed.parts.is_empty());
    }

    #[test]
    fn superseded_parse_publishes_intermediate_prefix_then_newest_installs() {
        let first_source = "First $x_superseded^2$.";
        let extended = format!("{first_source}\n\nSecond paragraph.");
        let further = format!("{extended}\n\nThird $y_superseded^2$.");
        let mut state = ReplyState::new(first_source.into(), 0x27272a);
        let last_parse = state.last_parse.expect("initial parse landed");

        // A parse starts for `extended`, but newer text arrives before it
        // lands: its generation is superseded.
        assert_eq!(
            state.plan_refresh(
                extended.clone().into(),
                0x27272a,
                last_parse + REPARSE_INTERVAL + Duration::from_millis(1),
            ),
            RefreshAction::Start
        );
        let stale_generation = state.generation;
        let stale = parse_reply(&extended, 0x27272a, first_source, &state.committed.clone());
        assert_eq!(
            state.plan_refresh(
                further.clone().into(),
                0x27272a,
                last_parse + REPARSE_INTERVAL + Duration::from_millis(2),
            ),
            RefreshAction::Start
        );

        // The stale snapshot strictly advances the displayed text, is a
        // prefix of the desired text, and is in the desired colour, so it
        // publishes as an intermediate result instead of freezing the
        // reply until the stream pauses.
        state.parse_generation = stale_generation;
        assert!(state.install_parse(
            stale_generation,
            extended.clone().into(),
            0x27272a,
            stale,
            last_parse,
        ));
        assert_eq!(&*state.source, extended.as_str());
        assert_eq!(
            part_shape_signatures(&state.parts),
            part_shape_signatures(&reply_parts(&extended, 0x27272a))
        );
        assert_eq!(&*state.desired_source, further.as_str());

        // The newest generation then installs normally, building on the
        // intermediate publish's committed prefix.
        let generation = state.generation;
        state.parse_generation = generation;
        let parsed = parse_reply(&further, 0x27272a, &extended, &state.committed.clone());
        assert!(state.install_parse(
            generation,
            further.clone().into(),
            0x27272a,
            parsed,
            last_parse,
        ));
        let expected = reply_parts(&further, 0x27272a);
        assert_eq!(
            part_shape_signatures(&state.parts),
            part_shape_signatures(&expected)
        );

        // A snapshot that is neither current nor advancing the displayed
        // text (here: desired text was replaced by unrelated content) is
        // still discarded without being displayed.
        let installed_parts = state.parts.clone();
        assert_eq!(
            state.plan_refresh(
                "Different $z_superseded^2$.".into(),
                0x27272a,
                last_parse + REPARSE_INTERVAL + Duration::from_millis(3),
            ),
            RefreshAction::Start
        );
        state.parse_generation = generation;
        let stale_further = parse_reply(
            &further,
            0x27272a,
            first_source,
            &CommittedReply::empty(0x27272a),
        );
        assert!(!state.install_parse(
            generation,
            further.into(),
            0x27272a,
            stale_further,
            last_parse,
        ));
        assert!(Arc::ptr_eq(&state.parts, &installed_parts));
    }

    #[test]
    fn incremental_streaming_parse_matches_full_parse_at_every_step() {
        // Each step appends a block: an inline-formula paragraph, a
        // fenced code block holding a literal formula and blank lines, a
        // display formula whose body contains a blank line, and a final
        // active paragraph.
        let steps = [
            "First $a_incremental^2$.",
            "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```",
            "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```\n\n$$\nb_incremental^2\n\nc_incremental^2\n$$",
            "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```\n\n$$\nb_incremental^2\n\nc_incremental^2\n$$\n\nAfter $d_incremental^2$ and \\(e_incremental\\).",
        ];
        let mut base = "";
        let mut committed = CommittedReply::empty(0x27272a);
        for step in steps {
            let parsed = parse_reply(step, 0x27272a, base, &committed);
            let expected = reply_parts(step, 0x27272a);
            assert_eq!(
                part_shape_signatures(&parsed.parts),
                part_shape_signatures(&expected),
                "incremental parse diverged at step: {step:?}"
            );
            // Once a stable boundary exists the committed prefix is a
            // proper prefix of the source, carried into the next step.
            base = step;
            committed = parsed.committed;
        }
        assert!(committed.prefix_len > 0, "later steps must reuse a prefix");
        assert!(committed.prefix_len < steps[3].len());
        // Only the committed blocks' formulas ($a…$ and the display
        // formula) are charged; the trailing paragraph's two are not
        // committed yet and must not be double-charged next parse.
        assert_eq!(committed.formulas, 2);
    }

    #[test]
    fn incremental_parse_keeps_a_loose_list_as_one_list() {
        // A blank line inside a loose list does not end it: committing
        // the first item before the second streams in would render two
        // lists where a full parse renders one.
        let steps = [
            "Intro $a_list^2$.\n\n- First $b_list$",
            "Intro $a_list^2$.\n\n- First $b_list$\n\n- Second $c_list$",
            "Intro $a_list^2$.\n\n- First $b_list$\n\n- Second $c_list$\n\nTail $d_list$.",
        ];
        let mut base = "";
        let mut committed = CommittedReply::empty(0x27272a);
        for step in steps {
            let parsed = parse_reply(step, 0x27272a, base, &committed);
            let expected = reply_parts(step, 0x27272a);
            assert_eq!(
                part_shape_signatures(&parsed.parts),
                part_shape_signatures(&expected),
                "loose-list step diverged: {step:?}"
            );
            base = step;
            committed = parsed.committed;
        }
    }

    #[test]
    fn incremental_parse_does_not_commit_trailing_list_or_quote_at_eof() {
        // A chunk ending on a blank line right after a list item or a
        // blockquote paragraph must not commit that block: the next
        // chunk may continue the same loose list / multi-paragraph
        // blockquote, and committing would permanently split it.
        let intro = "Intro $a_eof^2$.";
        for steps in [
            [
                "Intro $a_eof^2$.\n\n- First $b_eof$\n\n",
                "Intro $a_eof^2$.\n\n- First $b_eof$\n\n- Second $c_eof$",
            ],
            [
                "Intro $a_eof^2$.\n\n> Quote $b_eof$.\n\n",
                "Intro $a_eof^2$.\n\n> Quote $b_eof$.\n\n> More $c_eof$.",
            ],
            // An indented continuation paragraph is still part of the
            // list item: the block must stay marked as a list across it
            // so the trailing blank line does not commit at EOF.
            [
                "Intro $a_eof^2$.\n\n- First $b_eof$\n\n  Continuation $c_eof$.\n\n",
                "Intro $a_eof^2$.\n\n- First $b_eof$\n\n  Continuation $c_eof$.\n\n- Second $d_eof$",
            ],
        ] {
            let mut base = "";
            let mut committed = CommittedReply::empty(0x27272a);
            for (index, step) in steps.iter().enumerate() {
                let parsed = parse_reply(step, 0x27272a, base, &committed);
                let expected = reply_parts(step, 0x27272a);
                assert_eq!(
                    part_shape_signatures(&parsed.parts),
                    part_shape_signatures(&expected),
                    "eof-block step diverged: {step:?}"
                );
                if index == 0 {
                    assert!(
                        parsed.committed.prefix_len <= intro.len(),
                        "trailing list/quote block must not be committed at eof: {:?}",
                        &step[..parsed.committed.prefix_len.min(step.len())]
                    );
                }
                base = step;
                committed = parsed.committed;
            }
        }
    }

    #[test]
    fn adopting_a_new_pending_parse_counter_transfers_the_in_flight_count() {
        let mut state = ReplyState::new("First $x_counter^2$.".into(), 0x27272a);
        let old = Rc::new(Cell::new(1));
        state.pending_parses = old.clone();
        state.parse_generation = 7;

        // A reused entity (same scope/index, fresh counter from
        // `show_history`) adopts the new counter and transfers its
        // in-flight parse, so the pane's anchor keeps waiting.
        let new = Rc::new(Cell::new(0));
        state.adopt_pending_parses(new.clone());
        assert!(Rc::ptr_eq(&state.pending_parses, &new));
        assert_eq!(old.get(), 0);
        assert_eq!(new.get(), 1);

        // With nothing in flight only the pointer moves.
        state.parse_generation = 0;
        let newer = Rc::new(Cell::new(0));
        state.adopt_pending_parses(newer.clone());
        assert!(Rc::ptr_eq(&state.pending_parses, &newer));
        assert_eq!(
            new.get(),
            1,
            "finished parse stays counted on its old counter"
        );
        assert_eq!(newer.get(), 0);

        // Adopting the already-current counter is a no-op.
        state.parse_generation = 3;
        state.adopt_pending_parses(newer.clone());
        assert_eq!(newer.get(), 0);
    }

    #[test]
    fn dropping_reply_state_with_a_parse_in_flight_releases_its_count() {
        // Unmounting mid-parse cancels the task before `install_parse`
        // can decrement; `Drop` must release the count itself or the
        // pane's scroll anchor would wait forever.
        let counter = Rc::new(Cell::new(1));
        let mut state = ReplyState::new("First $x_drop^2$.".into(), 0x27272a);
        state.pending_parses = counter.clone();
        state.parse_generation = 7;
        drop(state);
        assert_eq!(counter.get(), 0);

        // No parse in flight: drop leaves other states' counts alone.
        let mut state = ReplyState::new("First $x_drop^2$.".into(), 0x27272a);
        state.pending_parses = counter.clone();
        counter.set(2);
        drop(state);
        assert_eq!(counter.get(), 2);
    }

    #[test]
    fn nested_definition_in_suffix_falls_back_to_a_full_parse() {
        // Definitions nested in containers are invisible to a line scan;
        // the AST guard must still catch them so a later definition
        // cannot change how committed reference-style links render.
        assert!(contains_definition("> [pic]: https://example.org/pic.png"));
        assert!(contains_definition("- [pic]: https://example.org/pic.png"));
        assert!(!contains_definition("Just [pic] and $x_nested_def^2$."));

        let first = "See [pic] and $x_nested_def^2$.\n\nMore text here.";
        let first_parsed = parse_reply(first, 0x27272a, "", &CommittedReply::empty(0x27272a));
        assert!(first_parsed.committed.prefix_len > 0);
        let extended = format!("{first}\n\n> [pic]: https://example.org/pic.png");
        let parsed = parse_reply(&extended, 0x27272a, first, &first_parsed.committed);
        let expected = reply_parts(&extended, 0x27272a);
        assert_eq!(
            part_shape_signatures(&parsed.parts),
            part_shape_signatures(&expected),
            "a nested definition must not change incremental output"
        );
        // The fallback commits nothing built incrementally.
        assert_eq!(parsed.committed.prefix_len, 0);
    }

    #[test]
    fn incremental_parse_preserves_the_full_parsers_budget_order() {
        // A full parse charges a display formula before the inline
        // formulas in the segment preceding it. With the inline budget
        // already spent on committed blocks, the incremental parse must
        // fall back to a full parse instead of starving the display.
        let inlines = (0..MAX_FORMULAS_PER_REPLY)
            .map(|index| format!("$x_order_{index}$"))
            .collect::<Vec<_>>()
            .join(" ");
        let first = format!("{inlines}.\n\nTail start.");
        let first_parsed = parse_reply(&first, 0x27272a, "", &CommittedReply::empty(0x27272a));
        assert_eq!(first_parsed.committed.formulas, MAX_FORMULAS_PER_REPLY);

        let extended = format!("{first}\n\n$$x_order_display$$");
        let parsed = parse_reply(&extended, 0x27272a, &first, &first_parsed.committed);
        let expected = reply_parts(&extended, 0x27272a);
        assert_eq!(
            part_shape_signatures(&parsed.parts),
            part_shape_signatures(&expected),
            "budget order changed which formulas render"
        );
        // The display formula renders, and one committed inline (the
        // last that fits after it) stays literal instead.
        assert!(
            parsed
                .parts
                .iter()
                .any(|part| matches!(part, ReplyPart::Formula { .. })),
            "display formula must win a budget slot in full-parse order"
        );
        let inline_count = parsed.parts.iter().fold(0, |count, part| match part {
            ReplyPart::Inline(paragraph) => count + paragraph.formulas().count(),
            _ => count,
        });
        assert_eq!(inline_count, MAX_FORMULAS_PER_REPLY - 1);
    }

    #[test]
    fn incremental_parse_preserves_formula_budgets_across_committed_blocks() {
        // 40 display formulas: a full parse renders only the first
        // MAX_FORMULAS_PER_REPLY. Splitting the append across two steps
        // must land on the same count, charged across the committed
        // prefix and the trailing re-parse alike.
        let mut source = String::new();
        for index in 0..40 {
            source.push_str(&format!("$$x_budget_{index}$$\n\n"));
        }
        let halfway = source
            .match_indices("\n\n")
            .nth(20)
            .map(|(index, _)| index + 2)
            .expect("halfway boundary");
        let first = &source[..halfway];
        let first_parsed = parse_reply(first, 0x27272a, "", &CommittedReply::empty(0x27272a));
        assert_eq!(first_parsed.committed.formulas, 21);

        let parsed = parse_reply(&source, 0x27272a, first, &first_parsed.committed);
        let expected = reply_parts(&source, 0x27272a);
        assert_eq!(
            part_shape_signatures(&parsed.parts),
            part_shape_signatures(&expected),
            "budget carry-over changed the rendered formulas"
        );
        assert_eq!(parsed.committed.formulas, MAX_FORMULAS_PER_REPLY);
        assert_eq!(
            parsed
                .parts
                .iter()
                .filter(|part| matches!(part, ReplyPart::Formula { .. }))
                .count(),
            MAX_FORMULAS_PER_REPLY
        );
    }

    #[test]
    fn colour_change_reparses_and_releases_superseded_textures() {
        let _cache_guard = lock_cache_tests();
        let source = "$$x_colour_change^2$$";
        let mut state = ReplyState::new(source.into(), 0x27272a);
        let old_ptr = state
            .parts
            .iter()
            .find_map(|part| match part {
                ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
                _ => None,
            })
            .expect("old-colour formula");

        // The colour change starts immediately (never throttled) and
        // drops the committed prefix rendered in the old colour.
        let action = state.plan_refresh(
            source.into(),
            0xffffff,
            state.last_parse.expect("parsed") + Duration::from_millis(1),
        );
        assert_eq!(action, RefreshAction::Start);
        assert!(state.committed.parts.is_empty());

        let generation = state.generation;
        state.parse_generation = generation;
        let parsed = parse_reply(source, 0xffffff, source, &state.committed.clone());
        assert!(state.install_parse(
            generation,
            source.into(),
            0xffffff,
            parsed,
            state.last_parse.expect("parsed"),
        ));
        assert_eq!(state.color, 0xffffff);
        let new_ptr = state
            .parts
            .iter()
            .find_map(|part| match part {
                ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
                _ => None,
            })
            .expect("new-colour formula");
        assert_ne!(old_ptr, new_ptr, "colour change must re-rasterize");

        // Evicting the superseded old-colour raster from the shared cache
        // queues it for dropping now that no displayed part references it,
        // while the visible new-colour raster must survive the same drain.
        for index in 0..(math_image::MAX_CACHED_MATH_IMAGES + 16) {
            math_image::render_cached(&format!("x_colour_fill_{index}"), true, 13.0, 0x27272a)
                .expect("fill render");
        }
        let drops = math_image::take_exclusive_pending_image_drops();
        assert!(
            drops
                .iter()
                .any(|image| Arc::as_ptr(image) as usize == old_ptr),
            "superseded old-colour texture should be droppable"
        );
        assert!(
            drops
                .iter()
                .all(|image| Arc::as_ptr(image) as usize != new_ptr),
            "visible new-colour texture must not be dropped"
        );
    }

    #[test]
    fn formula_count_and_area_limits_apply_to_cached_and_fresh_renders() {
        let mut many = String::new();
        for index in 0..40 {
            many.push_str(&format!("$$x_count_limit_{index}$$\n\n"));
        }
        let parts = reply_parts(&many, 0x27272a);
        assert_eq!(
            parts
                .iter()
                .filter(|part| matches!(part, ReplyPart::Formula { .. }))
                .count(),
            MAX_FORMULAS_PER_REPLY
        );

        // Too little remaining area: the formula stays literal Markdown.
        let mut math = ReplyMath::new(0x27272a);
        math.remaining_area = 1.0;
        let parts = reply_parts_with_math("$$x_area_limit^2$$", &mut math);
        assert!(
            parts
                .iter()
                .all(|part| matches!(part, ReplyPart::Markdown(_))),
            "area-starved reply must not render the formula: {parts:?}",
            parts = parts.len()
        );

        // The same formula renders for a reply whose budget allows it; the
        // area check is per reply, not a cache poison.
        let parts = reply_parts("$$x_area_limit^2$$", 0x27272a);
        assert!(matches!(parts.first(), Some(ReplyPart::Formula { .. })));

        // No formulas at all once the count budget is spent.
        let mut math = ReplyMath::new(0x27272a);
        math.remaining_formulas = 0;
        let parts = reply_parts_with_math("$$x_area_limit^2$$", &mut math);
        assert!(matches!(parts.as_slice(), [ReplyPart::Markdown(_)]));
    }

    #[cfg(feature = "ui-tests")]
    #[gpui::test]
    fn streaming_timer_reparses_the_pending_reply_at_interval_expiry(
        cx: &mut gpui::TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::{Context, Render};

        struct StreamingReplyView {
            source: SharedString,
            palette: Palette,
        }

        impl Render for StreamingReplyView {
            fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
                div().child(assistant_reply(
                    0,
                    "".into(),
                    std::rc::Rc::new(std::cell::Cell::new(0)),
                    self.source.clone(),
                    self.palette,
                ))
            }
        }

        cx.update(crate::initialize_app);
        let (view, cx) = cx.add_window_view(|_, cx| StreamingReplyView {
            source: "First $x_timer^2$.".into(),
            palette: Palette::for_theme(cx),
        });
        // The parse runs on the background executor; once it lands, the
        // formula appears. (The test harness draws until parked on
        // window creation, so the empty first frame itself is not
        // observable here — the plan/install tests above pin that the
        // scheduling render never parses.)
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("assistant-math-line").is_some());

        // A streaming append inside the interval is held back: the display
        // formula from the new chunk is not parsed yet.
        cx.update(|_, app| {
            view.update(app, |view, cx| {
                view.source = "First $x_timer^2$.\n\n$$y_timer^2$$".into();
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("assistant-formula-1").is_none());

        // The single re-parse timer fires at expiry and re-renders the
        // pending reply without any further source change.
        cx.background_executor
            .advance_clock(REPARSE_INTERVAL + Duration::from_millis(1));
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("assistant-formula-1").is_some());
    }

    #[cfg(feature = "ui-tests")]
    #[gpui::test]
    fn background_parse_keeps_previous_parts_visible_and_rerenders_on_colour_change(
        cx: &mut gpui::TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::{Context, Render};

        struct ColourReplyView {
            source: SharedString,
            palette: Palette,
        }

        impl Render for ColourReplyView {
            fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
                div().child(assistant_reply(
                    0,
                    "".into(),
                    std::rc::Rc::new(std::cell::Cell::new(0)),
                    self.source.clone(),
                    self.palette,
                ))
            }
        }

        cx.update(crate::initialize_app);
        let (view, cx) = cx.add_window_view(|_, cx| ColourReplyView {
            source: "First $x_background^2$.".into(),
            palette: Palette::for_theme(cx),
        });
        // (a) The background parse lands and updates the UI. (The test
        // harness draws until parked on window creation, so it cannot
        // observe the pre-parse frame; the pure plan/install tests pin
        // that scheduling never parses or replaces the displayed parts.)
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("assistant-math-line").is_some());

        // A colour change keeps the previous parts on screen while the
        // new-colour parse runs in the background, then swaps them in.
        cx.update(|_, app| {
            view.update(app, |view, cx| {
                view.palette.text = 0x123456;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("assistant-math-line").is_some());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("assistant-math-line").is_some(),
            "re-coloured parse must land without blanking the reply"
        );
    }

    #[test]
    fn validates_only_absolute_web_urls_without_credentials() {
        assert!(safe_link("HTTP://example.org"));
        assert!(safe_link("https://[::1]:8443/?q=a@b"));
        assert!(safe_link("https://例え.jp/資料"));
        for target in [
            "https://user@example.org",
            "https://@example.org",
            "https:///example.org",
            "https://example.org\\resource",
            "https://example.org\n/file",
            "//example.org",
            "relative/path",
            "mailto:test@example.org",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            assert!(!safe_link(target), "{target}");
        }
    }
}
