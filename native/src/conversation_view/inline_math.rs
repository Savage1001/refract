use super::{REPLY_FONT_SIZE, REPLY_LINE_HEIGHT, ReplyMath, nodes, safe_link, span};
use crate::{Palette, math_image, monospace_font};
use ::markdown::{ParseOptions, mdast::Node};
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, FocusHandle, FontStyle, FontWeight, HighlightStyle,
    Hsla, IntoElement, KeyDownEvent, MouseButton, Pixels, Point, SharedString, StrikethroughStyle,
    StyledText, TextLayout, UnderlineStyle, Window, canvas, div, img, prelude::*, px, rgb,
};
use gpui_component::tooltip::Tooltip;
use regex::Regex;
use std::{cell::Cell, collections::HashMap, ops::Range, rc::Rc, sync::LazyLock};

const FIRST_MARKER: u32 = 0xf0000;
const MAX_FORMULAS: usize = 32;

#[derive(Clone)]
struct InlineFormula {
    source: SharedString,
    original: SharedString,
    image: math_image::MathImage,
}

#[derive(Clone, Default, PartialEq)]
struct Marks {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<SharedString>,
}

#[derive(Clone)]
enum Run {
    Text { value: String, marks: Marks },
    Formula(InlineFormula),
}

type Word = Vec<Run>;
type Line = Vec<Word>;

#[derive(Clone)]
pub(super) struct Paragraph {
    lines: Vec<Line>,
}

impl Paragraph {
    #[cfg(test)]
    pub(super) fn formulas(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().flatten().flatten().filter_map(|run| {
            if let Run::Formula(formula) = run {
                Some(formula.source.as_ref())
            } else {
                None
            }
        })
    }

    pub(super) fn element(
        &self,
        id: SharedString,
        palette: Palette,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let mut plain = String::new();
        let mut runs = Vec::new();
        // Render by reference: the paragraph lives behind an `Arc` in the
        // cached reply parts, so a frame must not consume (and deep-clone)
        // it just to build elements.
        for (index, line) in self.lines.iter().enumerate() {
            if index > 0 {
                plain.push('\n');
            }
            runs.push(
                line.iter()
                    .map(|word| {
                        word.iter()
                            .map(|run| {
                                let start = plain.len();
                                plain.push_str(match run {
                                    Run::Text { value, .. } => value,
                                    Run::Formula(formula) => &formula.original,
                                });
                                (start..plain.len(), run)
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let text: SharedString = plain.into();
        let state = window.use_keyed_state(id.clone(), cx, |_, cx| {
            Selection::new(text.clone(), cx.focus_handle())
        });
        if state.read(cx).text != text {
            state.update(cx, |state, _| {
                *state = Selection::new(text.clone(), state.focus.clone())
            });
        }
        let state = state.read(cx);
        let focus = state.focus.clone();
        let anchor = state.anchor.clone();
        let head = state.head.clone();
        let dragging = state.dragging.clone();
        let selected = state.range();
        let highlight = Hsla::from(rgb(palette.focus)).opacity(0.24);
        let font = cx.text_system().resolve_font(&window.text_style().font());
        let baseline = cx
            .text_system()
            .baseline_offset(font, REPLY_FONT_SIZE, REPLY_LINE_HEIGHT)
            - REPLY_LINE_HEIGHT / 2.;
        let mut hits = Vec::new();
        let lines: Vec<_> = runs
            .into_iter()
            .enumerate()
            .map(|(line, words)| {
                div()
                    .id(line)
                    .debug_selector(|| "assistant-math-line".into())
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .min_h(REPLY_LINE_HEIGHT)
                    .children(words.into_iter().enumerate().map(|(word, runs)| {
                        div().id(word).flex_none().flex().items_center().children(
                            runs.into_iter().enumerate().map(|(index, (range, run))| {
                                let bounds = Rc::new(Cell::new(Bounds::default()));
                                let capture = bounds.clone();
                                let bounds_probe = canvas(
                                    move |bounds, _, _| capture.set(bounds),
                                    |_, (), _, _| {},
                                )
                                .absolute()
                                .inset_0();
                                let overlap =
                                    selected.start.max(range.start)..selected.end.min(range.end);
                                let selected = (!overlap.is_empty()).then(|| {
                                    (overlap.start - range.start)..(overlap.end - range.start)
                                });
                                match run {
                                    Run::Text { value, marks } => {
                                        let (child, layout) = text_run(
                                            index,
                                            value.clone(),
                                            marks.clone(),
                                            palette,
                                            selected.map(|range| (range, highlight)),
                                            state,
                                            bounds_probe,
                                        );
                                        hits.push(Hit {
                                            range,
                                            bounds,
                                            layout: Some(layout),
                                        });
                                        child
                                    }
                                    Run::Formula(formula) => {
                                        let tex = formula.source.clone();
                                        // Position the raster on the text baseline while keeping
                                        // enough room above and below it for tall expressions.
                                        let padding = 2. * (baseline + formula.image.depth)
                                            - formula.image.height;
                                        hits.push(Hit {
                                            range,
                                            bounds,
                                            layout: None,
                                        });
                                        div()
                                            .id(index)
                                            .role(gpui::Role::Math)
                                            .aria_label(tex.clone())
                                            .debug_selector(|| "assistant-inline-math".into())
                                            .relative()
                                            .flex_none()
                                            .pt(padding.max(px(0.)))
                                            .pb((-padding).max(px(0.)))
                                            .when(selected.is_some(), |formula| {
                                                formula.bg(highlight)
                                            })
                                            .child(
                                                img(formula.image.image.clone())
                                                    .w(formula.image.width)
                                                    .h(formula.image.height),
                                            )
                                            .child(bounds_probe)
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(tex.clone()).build(window, cx)
                                            })
                                            .into_any_element()
                                    }
                                }
                            }),
                        )
                    }))
            })
            .collect();
        let hits = Rc::new(hits);
        let start_hits = hits.clone();
        let start_anchor = anchor.clone();
        let start_head = head.clone();
        let start_drag = dragging.clone();
        let start_focus = focus.clone();
        let end_drag = dragging.clone();
        let outside_drag = dragging.clone();
        let drag_head = head.clone();
        div()
            .id(id)
            .track_focus(&focus)
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .cursor_text()
            .children(lines)
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                if let Some(index) = hit_index(&start_hits, event.position) {
                    if !event.modifiers.shift {
                        start_anchor.set(index);
                    }
                    start_head.set(index);
                    start_drag.set(true);
                    window.focus(&start_focus, cx);
                    window.refresh();
                }
            })
            .on_mouse_move(move |event, window, _| {
                if dragging.get()
                    && event.pressed_button == Some(MouseButton::Left)
                    && let Some(index) = hit_index(&hits, event.position)
                    && drag_head.replace(index) != index
                {
                    window.refresh();
                }
            })
            .on_mouse_up(MouseButton::Left, move |_, _, _| end_drag.set(false))
            .on_mouse_up_out(MouseButton::Left, move |_, _, _| outside_drag.set(false))
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let copy = if cfg!(target_os = "macos") {
                    modifiers.platform
                } else {
                    modifiers.control
                };
                if copy
                    && !modifiers.alt
                    && event.keystroke.key == "c"
                    && let Some(selected) = text.get(ordered_range(anchor.get(), head.get()))
                    && !selected.is_empty()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        selected.replace('\u{00a0}', " "),
                    ));
                    window.prevent_default();
                    cx.stop_propagation();
                }
            })
            .into_any_element()
    }
}

struct Selection {
    text: SharedString,
    focus: FocusHandle,
    anchor: Rc<Cell<usize>>,
    head: Rc<Cell<usize>>,
    dragging: Rc<Cell<bool>>,
}

impl Selection {
    fn new(text: SharedString, focus: FocusHandle) -> Self {
        Self {
            text,
            focus,
            anchor: Rc::default(),
            head: Rc::default(),
            dragging: Rc::default(),
        }
    }

    fn range(&self) -> Range<usize> {
        ordered_range(self.anchor.get(), self.head.get())
    }
}

fn ordered_range(a: usize, b: usize) -> Range<usize> {
    a.min(b)..a.max(b)
}

struct Hit {
    range: Range<usize>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    layout: Option<TextLayout>,
}

fn hit_index(hits: &[Hit], point: Point<Pixels>) -> Option<usize> {
    let key = |hit: &Hit| {
        let bounds = hit.bounds.get();
        let vertical = (bounds.top() - point.y)
            .max(point.y - bounds.bottom())
            .max(px(0.));
        let horizontal = (bounds.left() - point.x)
            .max(point.x - bounds.right())
            .max(px(0.));
        (vertical, horizontal)
    };
    let hit = hits.iter().min_by_key(|hit| key(hit))?;
    if let Some(layout) = &hit.layout {
        let byte = layout
            .index_for_position(point)
            .unwrap_or_else(|index| index);
        Some(hit.range.start + byte.min(hit.range.len()))
    } else if point.x < hit.bounds.get().center().x {
        Some(hit.range.start)
    } else {
        Some(hit.range.end)
    }
}

fn text_run(
    index: usize,
    text: String,
    marks: Marks,
    palette: Palette,
    selection_highlight: Option<(Range<usize>, Hsla)>,
    selection: &Selection,
    bounds_probe: impl IntoElement,
) -> (AnyElement, TextLayout) {
    let link_color = rgb(palette.focus).into();
    let link = marks.link;
    let highlight = HighlightStyle {
        font_weight: marks.bold.then_some(FontWeight::BOLD),
        font_style: marks.italic.then_some(FontStyle::Italic),
        color: link.as_ref().map(|_| link_color),
        underline: link.as_ref().map(|_| UnderlineStyle {
            color: Some(link_color),
            thickness: px(1.),
            ..Default::default()
        }),
        strikethrough: marks.strike.then_some(StrikethroughStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    };
    let len = text.len();
    let highlights = if let Some((selection, highlight_color)) = selection_highlight {
        vec![
            (0..selection.start, highlight),
            (
                selection.clone(),
                HighlightStyle {
                    background_color: Some(highlight_color),
                    ..highlight
                },
            ),
            (selection.end..len, highlight),
        ]
    } else {
        vec![(0..len, highlight)]
    };
    let text = StyledText::new(text).with_highlights(
        highlights
            .into_iter()
            .filter(|(range, _)| !range.is_empty()),
    );
    let layout = text.layout().clone();
    let element = div()
        .id(index)
        .flex_none()
        .whitespace_nowrap()
        .text_size(REPLY_FONT_SIZE)
        .line_height(REPLY_LINE_HEIGHT)
        .when(marks.code, |text| text.font_family(monospace_font()))
        .when_some(link, |text, url| {
            let anchor = selection.anchor.clone();
            let head = selection.head.clone();
            text.cursor_pointer().on_click(move |_, _, cx| {
                if anchor.get() == head.get() {
                    cx.open_url(&url);
                }
            })
        })
        .child(text)
        .child(bounds_probe)
        .into_any_element();
    (element, layout)
}

pub(super) fn paragraph(
    source: &str,
    block: &Node,
    definitions: &HashMap<&str, SharedString>,
    math: &mut ReplyMath,
) -> Option<Paragraph> {
    let range = span(block)?;
    let local = source.get(range.clone())?;
    if local.chars().any(|c| marker_index(c).is_some()) {
        return None;
    }
    let protected: Vec<_> = nodes(block)
        .filter(|node| {
            matches!(
                node,
                Node::InlineCode(_) | Node::Link(_) | Node::LinkReference(_)
            )
        })
        .filter_map(span)
        .map(|span| (span.start - range.start)..(span.end - range.start))
        .collect();
    let mut transformed = String::new();
    let mut formulas = Vec::new();
    let mut start = 0;
    for (location, tex) in candidates(local, &protected).take(MAX_FORMULAS) {
        let Some(image) = math.render(tex, false) else {
            continue;
        };
        transformed.push_str(&local[start..location.start]);
        transformed.push(char::from_u32(FIRST_MARKER + formulas.len() as u32)?);
        formulas.push(InlineFormula {
            source: tex.to_owned().into(),
            original: local[location.clone()].to_owned().into(),
            image,
        });
        start = location.end;
    }
    if formulas.is_empty() {
        return None;
    }
    transformed.push_str(&local[start..]);
    for (id, url) in definitions {
        // Identifiers have already been parsed from the sanitized source, and the
        // destination will be checked again at its use in the new paragraph.
        transformed.push_str(&format!("\n\n[{id}]: <{url}>"));
    }
    let root = ::markdown::to_mdast(&transformed, &ParseOptions::gfm()).ok()?;
    let [Node::Paragraph(parsed), rest @ ..] = root.children()?.as_slice() else {
        return None;
    };
    if !rest.iter().all(|node| matches!(node, Node::Definition(_))) {
        return None;
    }
    let mut layout = ParagraphBuilder::default();
    for child in &parsed.children {
        layout.node(child, &Marks::default(), &formulas, definitions)?;
    }
    layout.finish_word();
    layout.finish_line();
    (layout.rendered == formulas.len()).then_some(Paragraph {
        lines: layout.lines,
    })
}

fn candidates<'a>(
    source: &'a str,
    protected: &'a [Range<usize>],
) -> impl Iterator<Item = (Range<usize>, &'a str)> + 'a {
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$((?:\\[^\r\n]|[^$\\\r\n])+)\$|\\\(([^\r\n]+?)\\\)")
            .expect("valid inline math pattern")
    });
    let mut next = 0;
    std::iter::from_fn(move || {
        loop {
            let captures = INLINE.captures_at(source, next)?;
            let whole = captures.get(0)?;
            next = whole.start() + 1;
            let before = &source[..whole.start()];
            let after = &source[whole.end()..];
            if protected
                .iter()
                .any(|p| p.start < whole.end() && whole.start() < p.end)
                || before.bytes().rev().take_while(|&b| b == b'\\').count() % 2 != 0
            {
                continue;
            }
            let tex = if let Some(dollar) = captures.get(1) {
                let tex = dollar.as_str();
                if before.ends_with('$')
                    || after.starts_with('$')
                    || tex.starts_with(char::is_whitespace)
                    || tex.ends_with(char::is_whitespace)
                {
                    continue;
                }
                tex
            } else {
                captures.get(2)?.as_str()
            };
            next = whole.end();
            return Some((whole.start()..whole.end(), tex));
        }
    })
}

fn marker_index(ch: char) -> Option<usize> {
    let index = (ch as u32).checked_sub(FIRST_MARKER)? as usize;
    (index < MAX_FORMULAS).then_some(index)
}

#[derive(Default)]
struct ParagraphBuilder {
    lines: Vec<Line>,
    line: Line,
    word: Word,
    space: bool,
    rendered: usize,
}

impl ParagraphBuilder {
    fn finish_word(&mut self) {
        if !self.word.is_empty() {
            self.line.push(std::mem::take(&mut self.word));
        }
    }

    fn finish_line(&mut self) {
        self.space = false;
        self.lines.push(std::mem::take(&mut self.line));
    }

    fn break_before(&mut self) {
        if self.space {
            if !self.word.is_empty() {
                // Keep the separator on the previous word when the flex line wraps.
                self.push_text('\u{00a0}', &Marks::default());
            }
            self.finish_word();
            self.space = false;
        }
    }

    fn push_text(&mut self, ch: char, marks: &Marks) {
        if let Some(Run::Text {
            value,
            marks: previous,
        }) = self.word.last_mut()
            && previous == marks
        {
            value.push(ch);
        } else {
            self.word.push(Run::Text {
                value: String::from(ch),
                marks: marks.clone(),
            });
        }
    }

    fn text(&mut self, value: &str, marks: &Marks, formulas: &[InlineFormula]) {
        for ch in value.chars() {
            if ch.is_ascii_whitespace() {
                self.space = true;
            } else {
                self.break_before();
                if let Some(formula) = marker_index(ch).and_then(|index| formulas.get(index)) {
                    self.word.push(Run::Formula(formula.clone()));
                    self.rendered += 1;
                } else {
                    self.push_text(ch, marks);
                }
            }
        }
    }

    fn node(
        &mut self,
        node: &Node,
        marks: &Marks,
        formulas: &[InlineFormula],
        definitions: &HashMap<&str, SharedString>,
    ) -> Option<()> {
        let mut next = marks.clone();
        let children = match node {
            Node::Text(text) => {
                self.text(&text.value, marks, formulas);
                return Some(());
            }
            Node::InlineCode(code) => {
                next.code = true;
                self.text(&code.value, &next, formulas);
                return Some(());
            }
            Node::Break(_) | Node::Html(_) => {
                self.finish_word();
                self.finish_line();
                return Some(());
            }
            Node::Emphasis(node) => {
                next.italic = true;
                &node.children
            }
            Node::Strong(node) => {
                next.bold = true;
                &node.children
            }
            Node::Delete(node) => {
                next.strike = true;
                &node.children
            }
            Node::Link(node) if safe_link(&node.url) => {
                next.link = Some(node.url.clone().into());
                &node.children
            }
            Node::LinkReference(node) => {
                next.link = Some(
                    definitions
                        .get(node.identifier.as_str())
                        .filter(|url| safe_link(url))?
                        .clone(),
                );
                &node.children
            }
            _ => return None,
        };
        for child in children {
            self.node(child, &next, formulas, definitions)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_real_math_after_escaped_currency_and_code() {
        let source = r"Pay \$5 for `$code` and let $x_1$ or \(y^2\).";
        let code = source.find('`').unwrap();
        let code_end = code + source[code + 1..].find('`').unwrap() + 2;
        // One protected span, not a span containing every index in it.
        #[allow(clippy::single_range_in_vec_init)]
        let protected = [code..code_end];
        let formulas: Vec<_> = candidates(source, &protected).map(|(_, tex)| tex).collect();
        assert_eq!(formulas, ["x_1", "y^2"]);
    }
}
