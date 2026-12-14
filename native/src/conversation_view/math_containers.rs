use super::{
    REPLY_FONT_SIZE, REPLY_LINE_HEIGHT, ReplyLayout, ReplyMath, ReplyPart, contains_math_delimiter,
    literal_markdown, reply_parts_with_math, safe_markdown, span,
};
use ::markdown::mdast::Node;
use gpui::{AnyElement, App, Pixels, Role, SharedString, Window, div, prelude::*, px, rgb};
use std::borrow::Cow;

const LIST_INDENT: Pixels = px(40.);
/// Deepest container nesting parsed into math-aware parts. Deeper levels
/// fall back to standard Markdown, so hostile nesting cannot overflow the
/// stack through `parse` -> `reply_parts_with_math` -> `parse`.
const MAX_CONTAINER_DEPTH: usize = 16;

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
        &self,
        id: SharedString,
        layout: &ReplyLayout,
        list_depth: usize,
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
                .rounded(px(12.))
                .border_1()
                .border_color(rgb(layout.palette.sheet_rim))
                .bg(rgb(layout.palette.canvas))
                .p(px(12.))
                .gap(px(10.))
                .children(layout.elements(parts, &id, list_depth, window, cx))
                .into_any_element(),
            Self::List {
                start,
                spread,
                items,
            } => column
                .role(Role::List)
                .debug_selector(|| "assistant-math-list".into())
                .pl(LIST_INDENT)
                .when(*spread, |list| list.gap(px(9.75)))
                .children(items.iter().enumerate().map(|(index, item)| {
                    let number = start.map(|start| u64::from(start) + index as u64);
                    let scope = format!("{id}/item/{index}");
                    let mut children = layout
                        .elements(&item.parts, &scope, list_depth + 1, window, cx)
                        .into_iter();
                    let first = children.next();
                    div()
                        .id(index)
                        .role(Role::ListItem)
                        .relative()
                        .flex()
                        .flex_col()
                        .min_h(REPLY_LINE_HEIGHT)
                        .when(*spread, |item| item.gap(px(9.75)))
                        .child(list_marker(number, list_depth, layout.palette.text))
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

fn list_marker(number: Option<u64>, depth: usize, foreground: u32) -> impl IntoElement {
    let marker = div()
        .absolute()
        .left(-LIST_INDENT)
        .top_0()
        .w(LIST_INDENT)
        .h(REPLY_LINE_HEIGHT)
        .flex()
        .items_center()
        .justify_end();
    if let Some(number) = number {
        marker.pr(px(4.)).child(
            div()
                .id("list-number")
                .debug_selector(|| "assistant-list-number".into())
                .flex_none()
                .whitespace_nowrap()
                .text_size(REPLY_FONT_SIZE)
                .line_height(REPLY_LINE_HEIGHT)
                .child(format!("{number}.")),
        )
    } else {
        let bullet = div().flex_none().size(px(4.));
        let bullet = match depth {
            0 => bullet.rounded_full().bg(rgb(foreground)),
            1 => bullet
                .rounded_full()
                .border_1()
                .border_color(rgb(foreground)),
            _ => bullet.bg(rgb(foreground)),
        };
        marker.pr(px(10.)).child(bullet)
    }
}

pub(super) fn parse(
    source: &str,
    block: &Node,
    definitions: &[&str],
    depth: usize,
    math: &mut ReplyMath,
) -> Option<Container> {
    if depth >= MAX_CONTAINER_DEPTH {
        return None;
    }
    if !contains_math_delimiter(source.get(span(block)?)?) {
        return None;
    }
    let parts = |mut body: String, math: &mut ReplyMath| {
        for definition in definitions {
            body.push_str("\n\n");
            body.push_str(definition);
        }
        match safe_markdown(&body) {
            Some(markup) => reply_parts_with_math(&markup, depth + 1, math),
            None => vec![ReplyPart::Markdown(literal_markdown(&body).into())],
        }
    };
    match block {
        Node::Blockquote(_) => {
            let body = source
                .get(span(block)?)?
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
                let indent = child.position()?.start.column.saturating_sub(1);
                let body = list_item_source(source.get(span(child)?)?, indent, item.checked)?;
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

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext};

    #[gpui::test]
    fn keeps_the_complete_list_number_on_one_line(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        struct ListItemPreview;

        impl Render for ListItemPreview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().pl(LIST_INDENT).child(
                    div()
                        .id("list-item")
                        .debug_selector(|| "list-item".into())
                        .relative()
                        .h(REPLY_LINE_HEIGHT)
                        .child(list_marker(Some(1234), 0, 0x27272a)),
                )
            }
        }

        cx.update(crate::initialize_app);
        let (_, cx) = cx.add_window_view(|_, _| ListItemPreview);
        cx.refresh().unwrap();
        let item = cx.debug_bounds("list-item").unwrap();
        let marker = cx.debug_bounds("assistant-list-number").unwrap();
        assert!(marker.size.width >= px(30.) && marker.size.height <= px(22.));
        assert!((item.left() - marker.right() - px(4.)).abs() <= px(1.));
    }
}
