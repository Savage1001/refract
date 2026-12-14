use regex::Regex;
use std::sync::LazyLock;

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?P<heading>\\(?:part|chapter|section|subsection|subsubsection|paragraph|subparagraph)\*?)|(?P<verb>\\verb(?:\*[^\r\n]|[^A-Za-z*\r\n]))|(?P<begin_verbatim>\\begin\s*\{(?P<env>verbatim\*?|lstlisting|minted|comment)\})|\\(?s:.)|%[^\r\n]*|[{}]",
    )
    .expect("valid outline token pattern")
});

#[derive(Debug, Eq, PartialEq)]
pub struct Section<'a> {
    pub title: &'a str,
    pub offset: usize,
}

pub fn sections(source: &str) -> Vec<Section<'_>> {
    let mut openings: Vec<(usize, usize, usize)> = Vec::new();
    let mut headings = Vec::new();
    let mut depth = 0usize;
    let mut offset = 0;
    while let Some(captures) = TOKENS.captures_at(source, offset) {
        let token = captures.get(0).expect("outline token");
        offset = token.end();
        if let Some(heading) = captures.name("heading") {
            let Some(open) = title_open(source, heading.end()) else {
                continue;
            };
            depth += 1;
            openings.push((depth, heading.start(), open + 1));
            offset = open + 1;
            continue;
        }
        if let Some(environment) = captures.name("env") {
            let closing = format!("\\end{{{}}}", environment.as_str());
            offset = source[offset..]
                .find(&closing)
                .map_or(source.len(), |end| offset + end + closing.len());
            continue;
        }
        if captures.name("verb").is_some() {
            let delimiter = token.as_str().chars().next_back().expect("verb delimiter");
            let Some((end, character)) = source[offset..]
                .char_indices()
                .find(|&(_, character)| character == delimiter || matches!(character, '\r' | '\n'))
            else {
                break;
            };
            offset += end + character.len_utf8();
            continue;
        }
        match token.as_str() {
            "{" => depth += 1,
            "}" => {
                if openings
                    .last()
                    .is_some_and(|(open_depth, _, _)| *open_depth == depth)
                {
                    let (_, start, title_start) = openings.pop().expect("open heading");
                    headings.push((start, title_start, token.start()));
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    // Closed outer titles consume their nested commands. A malformed outer title
    // still lets a later closed heading appear.
    headings.sort_unstable();
    let mut previous_end = 0;
    headings
        .into_iter()
        .filter_map(|(offset, start, end)| {
            if offset < previous_end {
                return None;
            }
            previous_end = end + 1;
            (start < end).then(|| Section {
                title: &source[start..end],
                offset,
            })
        })
        .collect()
}

fn title_open(source: &str, index: usize) -> Option<usize> {
    let index = skip_space_and_comments(source, index);
    let index = if source[index..].starts_with('[') {
        skip_space_and_comments(source, skip_bracketed(source, index)?)
    } else {
        index
    };
    source[index..].starts_with('{').then_some(index)
}

fn skip_space_and_comments(source: &str, mut index: usize) -> usize {
    while let Some(character) = source[index..].chars().next() {
        if character.is_whitespace() {
            index += character.len_utf8();
        } else if character == '%' {
            index += source[index..]
                .find(['\r', '\n'])
                .unwrap_or(source.len() - index);
        } else {
            break;
        }
    }
    index
}

fn skip_bracketed(source: &str, mut index: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut brace_depth = 0usize;
    while let Some(character) = source[index..].chars().next() {
        match character {
            '\\' => {
                index += 1;
                if let Some(escaped) = source[index..].chars().next() {
                    index += escaped.len_utf8();
                }
            }
            '%' => {
                index += source[index..]
                    .find(['\r', '\n'])
                    .unwrap_or(source.len() - index);
            }
            '{' => {
                brace_depth += 1;
                index += 1;
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                index += 1;
            }
            '[' if brace_depth == 0 => {
                depth += 1;
                index += 1;
            }
            ']' if brace_depth == 0 => {
                depth = depth.checked_sub(1)?;
                index += 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => index += character.len_utf8(),
        }
    }
    None
}

#[derive(Debug, Eq, PartialEq)]
pub enum TitlePart<'a> {
    Text(&'a str),
    Math { formula: &'a str, source: &'a str },
}

pub fn title_parts(title: &str) -> Vec<TitlePart<'_>> {
    let mut parts = Vec::new();
    let mut text_start = 0;
    let mut index = 0;
    while let Some(ch) = title[index..].chars().next() {
        let rest = &title[index..];
        let delimiter = if rest.starts_with(r"\(") {
            Some((2, r"\)"))
        } else if rest.starts_with("$$") {
            index += 2;
            continue;
        } else if ch == '$' {
            Some((1, "$"))
        } else {
            None
        };
        if let Some((width, closing)) = delimiter
            && let Some(end) = math_end(&rest[width..], closing)
            && end != 0
        {
            if text_start < index {
                parts.push(TitlePart::Text(&title[text_start..index]));
            }
            let total = width + end + closing.len();
            parts.push(TitlePart::Math {
                formula: &rest[width..width + end],
                source: &rest[..total],
            });
            index += total;
            text_start = index;
        } else {
            index += ch.len_utf8();
            if ch == '\\' {
                index += title[index..].chars().next().map_or(0, char::len_utf8);
            }
        }
    }
    if text_start < title.len() {
        parts.push(TitlePart::Text(&title[text_start..]));
    }
    parts
}

fn math_end(source: &str, closing: &str) -> Option<usize> {
    let mut chars = source.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == '\n' {
            break;
        }
        if source[index..].starts_with(closing) {
            return Some(index);
        }
        if ch == '\\' && chars.next().is_some_and(|(_, ch)| ch == '\n') {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_balanced_titles_and_original_byte_offsets() {
        let source = concat!(
            "🙂 \\section{First {part} \\} \\section{nested}}\r\n",
            "\\subsection*{Second}\n\\section{}\n",
            "\\section{Unterminated \\subsubsection{Recovered}",
        );
        let rows = sections(source);
        assert_eq!(
            rows.iter().map(|row| row.title).collect::<Vec<_>>(),
            [r"First {part} \} \section{nested}", "Second", "Recovered"]
        );
        assert_eq!(&source[rows[0].offset..][..8], r"\section");
        assert_eq!(rows[0].offset, "🙂 ".len());
        assert_eq!(rows[2].offset, source.find(r"\subsubsection").unwrap());
    }

    #[test]
    fn ignores_commented_and_escaped_commands_and_reads_optional_short_titles() {
        let source = concat!(
            "% \\section{Commented out}\r\n",
            "\\\\section{Escaped}\\subsectiontitle{Different command}\n",
            "\\% \\section [Short]{Long title}\n",
            "\\subsection* {First part % } ignored\nsecond part}\n",
            "\\verb|%\\section{Literal}| \\section{After verb}\n",
            "\\verb*+%+ \\section{After starred verb}\n",
        );
        let rows = sections(source);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].title, "Long title");
        assert_eq!(rows[0].offset, source.find(r"\section [Short]").unwrap());
        assert_eq!(rows[1].title, "First part % } ignored\nsecond part");
        assert_eq!(rows[2].title, "After verb");
        assert_eq!(rows[3].title, "After starred verb");
    }

    #[test]
    fn recognizes_every_sectioning_command_with_and_without_a_star() {
        let source = concat!(
            "\\part{Part}\n\\part*{Starred part}\n",
            "\\chapter{Chapter}\n\\chapter*{Starred chapter}\n",
            "\\section{Section}\n\\section*{Starred section}\n",
            "\\subsection{Subsection}\n\\subsubsection*{Subsubsection}\n",
            "\\paragraph{Paragraph}\n\\paragraph*{Starred paragraph}\n",
            "\\subparagraph{Subparagraph}\n\\subparagraph*{Starred subparagraph}\n",
        );
        let rows = sections(source);
        assert_eq!(
            rows.iter().map(|row| row.title).collect::<Vec<_>>(),
            [
                "Part",
                "Starred part",
                "Chapter",
                "Starred chapter",
                "Section",
                "Starred section",
                "Subsection",
                "Subsubsection",
                "Paragraph",
                "Starred paragraph",
                "Subparagraph",
                "Starred subparagraph",
            ]
        );
        assert_eq!(rows[3].offset, source.find(r"\chapter*").unwrap());
        assert_eq!(rows[11].offset, source.find(r"\subparagraph*").unwrap());
    }

    #[test]
    fn skips_verbatim_listing_minted_and_comment_environments() {
        let source = concat!(
            "\\section{Before}\n",
            "\\begin{verbatim}\n\\section{Fake} unmatched { brace\n\\end{verbatim}\n",
            "\\begin{verbatim*}\n\\section{Fake starred}\n\\end{verbatim*}\n",
            "\\begin{lstlisting}[language=TeX]\n\\section{Fake listing}\n{ \\}\n\\end{lstlisting}\n",
            "\\begin{minted}{tex}\n\\section{Fake minted}\n\\end{minted}\n",
            "\\begin{comment}\n\\section{Fake comment}\n\\end{comment}\n",
            "\\section{Real}\n",
        );
        let rows = sections(source);
        assert_eq!(
            rows.iter().map(|row| row.title).collect::<Vec<_>>(),
            ["Before", "Real"]
        );
        assert_eq!(rows[1].offset, source.find(r"\section{Real}").unwrap());
        let unclosed = "\\section{Before}\n\\begin{verbatim}\n\\section{Fake}\n";
        assert_eq!(
            sections(unclosed)
                .iter()
                .map(|row| row.title)
                .collect::<Vec<_>>(),
            ["Before"]
        );
    }

    #[test]
    fn scans_balanced_optional_short_titles() {
        let source = concat!(
            "\\section[Short \\cite[p. 1]{k}]{Full Title}\n",
            "\\chapter*[Multi\nline % ] ignored\nshort]{Chapter title}\n",
            "\\paragraph[Escaped \\[bracket\\]]{Paragraph title}\n",
        );
        let rows = sections(source);
        assert_eq!(
            rows.iter().map(|row| row.title).collect::<Vec<_>>(),
            ["Full Title", "Chapter title", "Paragraph title"]
        );
    }

    #[test]
    fn ignores_brackets_inside_braces_in_short_titles() {
        let source = concat!(
            "\\section[Interval {[0, 1)}]{Full Title}\n",
            "\\section[Protected {unmatched ] brace}]{Other Title}\n",
        );
        let rows = sections(source);
        assert_eq!(
            rows.iter().map(|row| row.title).collect::<Vec<_>>(),
            ["Full Title", "Other Title"]
        );
    }

    #[test]
    fn identifies_both_inline_math_delimiters_and_preserves_escaped_currency() {
        assert_eq!(
            title_parts(r"Cost \$5, $J_{2}$ Truth, \(\Delta t=1800\) s"),
            [
                TitlePart::Text(r"Cost \$5, "),
                TitlePart::Math {
                    formula: "J_{2}",
                    source: "$J_{2}$"
                },
                TitlePart::Text(" Truth, "),
                TitlePart::Math {
                    formula: r"\Delta t=1800",
                    source: r"\(\Delta t=1800\)"
                },
                TitlePart::Text(" s"),
            ]
        );
        assert_eq!(
            title_parts("$$x$$ and $incomplete"),
            [TitlePart::Text("$$x$$ and $incomplete")]
        );
    }
}
