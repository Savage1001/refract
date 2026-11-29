use crate::{Palette, math_image, monospace_font};
use ::markdown::{ParseOptions, mdast::Node};
use gpui::{
    App, IntoElement, Pixels, RenderOnce, SharedString, Styled, Window, WindowAppearance, div, img,
    prelude::*, px, rems, rgb,
};
use gpui_component::{
    ActiveTheme,
    text::{TextView, TextViewStyle},
    tooltip::Tooltip,
};
use katex_native::katex::KatexContext;
use regex::Regex;
use std::{borrow::Cow, collections::HashMap, ops::Range, sync::LazyLock};
use url::Url;

const REPLY_FONT_SIZE: Pixels = px(13.);
const REPLY_LINE_HEIGHT: Pixels = px(21.45);

#[path = "inline_math.rs"]
mod inline_math;
#[path = "math_containers.rs"]
mod math_containers;

pub(super) fn assistant_reply(index: usize, source: &str, palette: Palette) -> impl IntoElement {
    AssistantReply {
        index,
        source: source.to_owned().into(),
        palette,
    }
}

#[derive(IntoElement)]
struct AssistantReply {
    index: usize,
    source: SharedString,
    palette: Palette,
}

struct ReplyState {
    source: SharedString,
    color: u32,
    parts: Vec<ReplyPart>,
}

#[derive(Clone)]
enum ReplyPart {
    Markdown(SharedString),
    Inline(inline_math::Paragraph),
    Container(math_containers::Container),
    Formula {
        source: SharedString,
        image: math_image::MathImage,
    },
}

impl ReplyState {
    fn new(source: SharedString, color: u32) -> Self {
        let parts = match safe_markdown(&source) {
            Some(markup) => reply_parts(&markup, color),
            None => vec![ReplyPart::Markdown(literal_markdown(&source).into())],
        };
        Self {
            source,
            color,
            parts,
        }
    }
}

impl RenderOnce for AssistantReply {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(("assistant-format", self.index), cx, |_, _| {
            ReplyState::new(self.source.clone(), self.palette.text)
        });
        if state.read(cx).source != self.source || state.read(cx).color != self.palette.text {
            state.update(cx, |state, _| {
                *state = ReplyState::new(self.source, self.palette.text)
            });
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
            is_dark: matches!(
                window.appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
            ..TextViewStyle::default()
        };
        // TextView keeps each Markdown fragment selectable. The keyed reply state
        // retains its rendered formula images across unrelated frame updates.
        let parts = state.read(cx).parts.clone();
        div()
            .id(("assistant-reply", self.index))
            .flex()
            .flex_col()
            .gap(px(10.))
            .children(ReplyLayout { palette, style }.elements(
                parts,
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
        parts: Vec<ReplyPart>,
        scope: &str,
        list_depth: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<gpui::AnyElement> {
        parts
            .into_iter()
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
                        TextView::markdown(id, markup)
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
                    ReplyPart::Formula { source, image } => div()
                        .id(id)
                        .role(gpui::Role::Math)
                        .aria_label(source.clone())
                        .debug_selector(move || format!("assistant-formula-{part}"))
                        .w_full()
                        .overflow_x_scroll()
                        .flex()
                        .child(
                            img(image.image)
                                .flex_none()
                                .w(image.width)
                                .h(image.height)
                                .mx_auto(),
                        )
                        .tooltip(move |window, cx| Tooltip::new(source.clone()).build(window, cx))
                        .into_any_element(),
                }
            })
            .collect()
    }
}

pub(super) struct ReplyMath {
    context: Option<KatexContext>,
    color: u32,
    remaining_formulas: usize,
    remaining_area: f32,
}

impl ReplyMath {
    fn new(color: u32) -> Self {
        Self {
            context: None,
            color,
            remaining_formulas: 32,
            remaining_area: 256. * 1024.,
        }
    }

    fn render(&mut self, tex: &str, display: bool) -> Option<math_image::MathImage> {
        if self.remaining_formulas == 0 || tex.is_empty() || tex.len() > 2048 {
            return None;
        }
        let image = math_image::render(
            self.context.get_or_insert_with(KatexContext::default),
            tex,
            display,
            13.0,
            self.color,
        )?;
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
                    Node::Paragraph(_) => {
                        inline_math::paragraph(markup, block, &urls, math).map(ReplyPart::Inline)
                    }
                    Node::List(_) | Node::Blockquote(_) => {
                        math_containers::parse(markup, block, &references, math)
                            .map(ReplyPart::Container)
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
    for captures in DISPLAY.captures_iter(markup).take(32) {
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
        if source.get(range.clone()).is_none() {
            return None;
        }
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
            ReplyPart::Container(Container::List {
                start: Some(4),
                items,
                ..
            }),
            ReplyPart::Container(Container::Quote(quote)),
            ..,
        ] = parts.as_slice()
        else {
            panic!("expected the ordered list and quote")
        };
        let [first, second] = items.as_slice() else {
            panic!("expected two numbered items")
        };
        let [
            ReplyPart::Inline(line),
            ReplyPart::Container(Container::List { items, .. }),
            ReplyPart::Formula { source, .. },
            ..,
        ] = first.parts.as_slice()
        else {
            panic!("expected the inline paragraph, nested list, and display equation")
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
