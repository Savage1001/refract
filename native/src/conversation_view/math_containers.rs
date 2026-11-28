use super::{
    ReplyLayout, ReplyMath, ReplyPart, contains_math_delimiter, literal_markdown,
    reply_parts_with_math, safe_markdown, span,
};
use ::markdown::mdast::Node;
use gpui::{AnyElement, App, SharedString, Window, div, prelude::*, px, relative, rgb};
use std::borrow::Cow;

#[derive(Clone)]
pub(super) enum Container {
    Quote(Vec<ReplyPart>),
    List {
        start: Option<u32>,
        spread: bool,
        items: Vec<ListItem>,
    },
}

#[derive(Clone)]
pub(super) struct ListItem {
    pub(super) checked: Option<bool>,
    pub(super) parts: Vec<ReplyPart>,
}

impl Container {
    pub(super) fn element(
        self,
        id: SharedString,
        layout: &ReplyLayout,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let column = div()
            .id(id.clone())
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col();
        match self {
            Self::Quote(parts) => column
                .debug_selector(|| "assistant-math-quote".into())
                .px(px(40.))
                .gap(px(9.75))
                .children(layout.elements(parts, &id, window, cx))
                .into_any_element(),
            Self::List {
                start,
                spread,
                items,
            } => column
                .debug_selector(|| "assistant-math-list".into())
                .pl(px(40.))
                .when(spread, |list| list.gap(px(9.75)))
                .children(items.into_iter().enumerate().map(|(index, item)| {
                    let marker = start
                        .map(|start| format!("{}.", u64::from(start) + index as u64))
                        .unwrap_or_else(|| "•".into());
                    let scope = format!("{id}/item/{index}");
                    let mut children = layout.elements(item.parts, &scope, window, cx).into_iter();
                    let first = children.next();
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .min_h(px(21.45))
                        .gap(px(9.75))
                        .child(
                            div()
                                .absolute()
                                .right(relative(1.))
                                .mr(px(5.))
                                .text_right()
                                .text_size(px(13.))
                                .line_height(px(21.45))
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .when_some(item.checked, |row, checked| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .size(px(13.))
                                            .my(px(4.))
                                            .mr(px(5.))
                                            .border_1()
                                            .rounded(px(2.))
                                            .border_color(rgb(layout.palette.border))
                                            .text_size(px(11.))
                                            .line_height(px(11.))
                                            .text_center()
                                            .when(checked, |box_| box_.child("✓")),
                                    )
                                })
                                .child(div().min_w(px(0.)).flex_1().children(first)),
                        )
                        .children(children)
                }))
                .into_any_element(),
        }
    }
}

pub(super) fn parse(
    source: &str,
    block: &Node,
    definitions: &[&str],
    math: &mut ReplyMath,
) -> Option<Container> {
    if !contains_math_delimiter(source.get(span(block)?)?) {
        return None;
    }
    let parts = |mut body: String, math: &mut ReplyMath| {
        for definition in definitions {
            body.push_str("\n\n");
            body.push_str(definition);
        }
        match safe_markdown(&body) {
            Some(markup) => reply_parts_with_math(&markup, math),
            None => vec![ReplyPart::Markdown(literal_markdown(&body).into())],
        }
    };
    match block {
        Node::Blockquote(_) => {
            let body = source[span(block)?]
                .split_inclusive('\n')
                .map(unquote)
                .collect();
            let parts = parts(body, math);
            has_equations(&parts).then_some(Container::Quote(parts))
        }
        Node::List(list) => {
            let mut items = Vec::with_capacity(list.children.len());
            for child in &list.children {
                let Node::ListItem(item) = child else {
                    return None;
                };
                let indent = child.position()?.start.column - 1;
                let body = list_item_source(&source[span(child)?], indent, item.checked)?;
                items.push(ListItem {
                    parts: parts(body, math),
                    checked: item.checked,
                });
            }
            items
                .iter()
                .any(|item| has_equations(&item.parts))
                .then_some(Container::List {
                    start: list.start,
                    spread: list.spread,
                    items,
                })
        }
        _ => None,
    }
}

fn has_equations(parts: &[ReplyPart]) -> bool {
    parts
        .iter()
        .any(|part| !matches!(part, ReplyPart::Markdown(_)))
}

fn unquote(line: &str) -> Cow<'_, str> {
    let (indent, text) = indentation(line, 0);
    if indent <= 3
        && let Some(quoted) = text.strip_prefix('>')
    {
        return remove_indent(quoted, indent + 1, 1);
    }
    Cow::Borrowed(line)
}

fn list_item_source(source: &str, indent: usize, checked: Option<bool>) -> Option<String> {
    let mut lines = source.split_inclusive('\n');
    let first = lines.next()?;
    let marker = first.bytes().take_while(u8::is_ascii_digit).count() + 1;
    let after_marker = first.get(marker..)?;
    let column = indent + marker;
    let (spaces, text) = indentation(after_marker, column);
    let padding = if text.trim_end_matches(['\r', '\n']).is_empty() || !(1..=4).contains(&spaces) {
        1
    } else {
        spaces
    };
    let mut body = remove_indent(after_marker, column, padding).into_owned();
    for line in lines {
        body.push_str(&remove_indent(line, 0, column + padding));
    }
    if checked.is_some() {
        let first_text = body.trim_start_matches([' ', '\t', '\r', '\n']);
        let without_box = first_text.get(3..)?.trim_start_matches([' ', '\t']);
        body.drain(..body.len() - without_box.len());
    }
    Some(body)
}

fn indentation(line: &str, start: usize) -> (usize, &str) {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let end = line[..line.len() - trimmed.len()]
        .bytes()
        .fold(start, advance_column);
    (end - start, trimmed)
}

fn remove_indent(line: &str, start: usize, width: usize) -> Cow<'_, str> {
    let limit = start + width;
    let mut column = start;
    let mut bytes = 0;
    while column < limit
        && let Some(&byte @ (b' ' | b'\t')) = line.as_bytes().get(bytes)
    {
        column = advance_column(column, byte);
        bytes += 1;
    }
    let rest = &line[bytes..];
    if column > limit {
        Cow::Owned(" ".repeat(column - limit) + rest)
    } else {
        Cow::Borrowed(rest)
    }
}

fn advance_column(column: usize, byte: u8) -> usize {
    column + if byte == b'\t' { 4 - column % 4 } else { 1 }
}
