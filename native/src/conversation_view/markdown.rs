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
    collections::HashMap,
    ops::Range,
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
    source: SharedString,
    palette: Palette,
) -> impl IntoElement {
    AssistantReply {
        index,
        source,
        palette,
    }
}

#[derive(IntoElement)]
struct AssistantReply {
    index: usize,
    source: SharedString,
    palette: Palette,
}

/// Minimum spacing between full re-parses while an append-only reply is
/// streaming in. Chunks arriving sooner keep showing the last parsed parts
/// (with the newest text held in `pending_source`) until the interval
/// elapses, which bounds `markdown::to_mdast` work on the UI thread to
/// roughly one parse per 60ms instead of one per token.
const REPARSE_INTERVAL: Duration = Duration::from_millis(60);

struct ReplyState {
    /// Source text the current `parts` were parsed from.
    source: SharedString,
    /// Latest streaming text not yet parsed because `REPARSE_INTERVAL` has
    /// not elapsed; parsing it is retried when `reparse_task` fires.
    pending_source: Option<SharedString>,
    color: u32,
    parts: Arc<[ReplyPart]>,
    last_parse: Instant,
    /// The single outstanding timer that re-renders this reply once the
    /// re-parse interval elapses. Dropping it (an immediate parse replaces
    /// the whole state) cancels the timer.
    reparse_task: Option<Task<()>>,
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

impl ReplyState {
    #[cfg(test)]
    fn new(source: SharedString, color: u32) -> Self {
        Self::parse(source, color, Instant::now())
    }

    fn parse(source: SharedString, color: u32, now: Instant) -> Self {
        let parts: Arc<[ReplyPart]> = match safe_markdown(&source) {
            Some(markup) => reply_parts(&markup, color).into(),
            None => vec![ReplyPart::Markdown(literal_markdown(&source).into())].into(),
        };
        Self {
            source,
            pending_source: None,
            color,
            parts,
            last_parse: now,
            reparse_task: None,
        }
    }

    /// Adopts `source`, re-parsing unless it is a streaming append that
    /// arrived inside `REPARSE_INTERVAL`. Returns `true` when the previous
    /// parts are still being shown and the caller should schedule
    /// `schedule_reparse` so the pending text is parsed once the interval
    /// elapses. Non-append replacements (a different conversation at this
    /// index, an edit) and colour changes always parse immediately.
    fn refresh(&mut self, source: SharedString, color: u32, now: Instant) -> bool {
        if color != self.color {
            *self = Self::parse(source, color, now);
            return false;
        }
        if source == self.source {
            self.pending_source = None;
            return false;
        }
        let streaming_append = source.starts_with(self.source.as_ref());
        if streaming_append && now.saturating_duration_since(self.last_parse) < REPARSE_INTERVAL {
            self.pending_source = Some(source);
            return true;
        }
        *self = Self::parse(source, color, now);
        false
    }

    /// Schedules the one outstanding re-parse timer for the interval still
    /// remaining since `last_parse`. Later streaming chunks reuse the same
    /// timer (its deadline cannot move: `last_parse` is unchanged while
    /// throttled), and replacing this state drops — cancelling — the task.
    /// At expiry the timer clears itself and notifies this state, which
    /// re-renders the owning conversation pane exactly once; that render
    /// re-parses the pending text.
    fn schedule_reparse(&mut self, cx: &mut Context<Self>, now: Instant) {
        if self.reparse_task.is_some() {
            return;
        }
        let remaining =
            REPARSE_INTERVAL.saturating_sub(now.saturating_duration_since(self.last_parse));
        let timer = cx.background_executor().timer(remaining);
        self.reparse_task = Some(cx.spawn(async move |state, cx| {
            timer.await;
            let _ = state.update(cx, |state, cx| {
                state.reparse_task = None;
                cx.notify();
            });
        }));
    }
}

impl RenderOnce for AssistantReply {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(("assistant-format", self.index), cx, |_, cx| {
            ReplyState::parse(
                self.source.clone(),
                self.palette.text,
                cx.background_executor().now(),
            )
        });
        state.update(cx, |state, cx| {
            let now = cx.background_executor().now();
            if state.refresh(self.source.clone(), self.palette.text, now) {
                // One cancellable timer per throttled reply, expiring when
                // the interval elapses — no per-frame retry spin.
                state.schedule_reparse(cx, now);
            }
        });
        // Release GPU textures of math images evicted from the shared cache
        // while parsing above (or by an earlier update on this thread) once
        // no visible reply part references them anymore.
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
                &format!("assistant/{}", self.index),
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

    #[test]
    fn cached_rendering_produces_identical_parts_and_reuses_rasters() {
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
        let first_source = "First $x_throttled^2$.";
        let extended = format!("{first_source}\n\nSecond paragraph.");
        let mut state = ReplyState::new(first_source.into(), 0x27272a);
        let parsed_parts = state.parts.clone();

        // A chunk arriving inside the interval keeps the parsed parts and
        // holds the new text as pending instead of re-parsing everything.
        let pending = state.refresh(
            extended.clone().into(),
            0x27272a,
            state.last_parse + Duration::from_millis(10),
        );
        assert!(pending);
        assert!(Arc::ptr_eq(&state.parts, &parsed_parts));
        assert_eq!(state.pending_source.as_deref(), Some(extended.as_str()));

        // Once the interval elapses the pending text is parsed and produces
        // exactly the parts a fresh full parse of the extended text yields.
        let pending = state.refresh(
            extended.clone().into(),
            0x27272a,
            state.last_parse + REPARSE_INTERVAL + Duration::from_millis(1),
        );
        assert!(!pending);
        assert!(state.pending_source.is_none());
        let expected = reply_parts(&extended, 0x27272a);
        assert_eq!(part_signatures(&state.parts), part_signatures(&expected));

        // A colour change is never throttled.
        let pending = state.refresh(
            extended.into(),
            0xffffff,
            state.last_parse + Duration::from_millis(1),
        );
        assert!(!pending);
        assert_eq!(state.color, 0xffffff);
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
                div().child(assistant_reply(0, self.source.clone(), self.palette))
            }
        }

        cx.update(crate::initialize_app);
        let (view, cx) = cx.add_window_view(|_, cx| StreamingReplyView {
            source: "First $x_timer^2$.".into(),
            palette: Palette::for_theme(cx),
        });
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
