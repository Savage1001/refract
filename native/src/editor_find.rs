use regex::{Regex, RegexBuilder};
use std::{ops::Range, sync::LazyLock};

static WORD_CHARACTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{M}\p{N}\p{Pc}]").expect("valid Unicode word classes"));

pub struct FindQuery {
    expression: Regex,
    whole_word: bool,
}

#[derive(Clone)]
pub enum FindDirection {
    AtOrAfter(usize),
    Before(usize),
    Selection(Range<usize>),
}

pub struct FindResults {
    pub count: usize,
    pub current: Option<FindMatch>,
}

pub struct FindMatch {
    pub index: usize,
    pub bytes: Range<usize>,
}

impl FindQuery {
    pub fn new(query: &str, match_case: bool, whole_word: bool) -> Option<Self> {
        if query.is_empty() {
            return None;
        }
        let expression = RegexBuilder::new(&regex::escape(query))
            .case_insensitive(!match_case)
            .build()
            .ok()?;
        Some(Self {
            expression,
            whole_word,
        })
    }

    fn matches<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        self.expression.find_iter(text).filter_map(|found| {
            let range = found.range();
            // ASCII fast path: for ASCII the Unicode word classes
            // [\p{L}\p{M}\p{N}\p{Pc}] reduce exactly to alphanumeric or '_',
            // so the regex only runs for non-ASCII boundary characters.
            let is_word = |ch: char| {
                if ch.is_ascii() {
                    ch.is_ascii_alphanumeric() || ch == '_'
                } else {
                    WORD_CHARACTER.is_match(ch.encode_utf8(&mut [0; 4]))
                }
            };
            (!self.whole_word
                || (!text[..range.start].chars().next_back().is_some_and(is_word)
                    && !text[range.end..].chars().next().is_some_and(is_word)))
            .then_some(range)
        })
    }

    /// Collect every match's byte range in one pass. The ranges come out
    /// sorted by start offset, which is the invariant `find_in_matches`
    /// relies on for its binary searches.
    pub fn collect_matches(&self, text: &str) -> Vec<Range<usize>> {
        self.matches(text).collect()
    }

    pub fn find(&self, text: &str, direction: FindDirection, wrap: bool) -> FindResults {
        let matches = self.collect_matches(text);
        find_in_matches(&matches, direction, wrap)
    }

    pub fn replace_all(&self, text: &str, replacement: &str) -> Option<String> {
        let mut matches = self.matches(text).peekable();
        matches.peek()?;
        let mut result = String::with_capacity(text.len());
        let mut previous = 0;
        for range in matches {
            result.push_str(&text[previous..range.start]);
            result.push_str(replacement);
            previous = range.end;
        }
        result.push_str(&text[previous..]);
        Some(result)
    }
}

/// Resolve a find direction against cached matches sorted by start offset.
///
/// Each direction is a single `partition_point` binary search, so resolving
/// against `M` cached matches costs O(log M) and never scans the document:
/// - `AtOrAfter(offset)`: first match starting at or after `offset`.
/// - `Before(offset)`: last match starting before `offset`.
/// - `Selection(range)`: the match exactly equal to `range`.
///
/// With `wrap`, a miss wraps to the first (`AtOrAfter`) or last (`Before`)
/// match; `Selection` never wraps, matching the historical full-scan
/// behaviour of `FindQuery::find`.
pub fn find_in_matches(
    matches: &[Range<usize>],
    direction: FindDirection,
    wrap: bool,
) -> FindResults {
    let index = match &direction {
        FindDirection::AtOrAfter(offset) => {
            let at = matches.partition_point(|range| range.start < *offset);
            (at < matches.len()).then_some(at).or_else(|| {
                // Wrap to the first match.
                wrap.then_some(0).filter(|_| !matches.is_empty())
            })
        }
        FindDirection::Before(offset) => {
            let before = matches.partition_point(|range| range.start < *offset);
            (before > 0).then(|| before - 1).or_else(|| {
                wrap.then_some(matches.len().saturating_sub(1))
                    .filter(|_| !matches.is_empty())
            })
        }
        FindDirection::Selection(selection) => {
            let at = matches.partition_point(|range| range.start < selection.start);
            (at < matches.len() && matches[at] == *selection).then_some(at)
        }
    };
    FindResults {
        count: matches.len(),
        current: index.map(|index| FindMatch {
            index: index + 1,
            bytes: matches[index].clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_case_folded_whole_words_without_changing_offsets() {
        let query = FindQuery::new("cat", false, true).unwrap();
        let text = "🙂 İ CAT scatter cat\u{301} cat_ catβ cat 😺";
        let first = query.find(text, FindDirection::AtOrAfter(0), false);
        assert_eq!(first.count, 2);
        let first = first.current.unwrap();
        assert_eq!(first.index, 1);
        assert_eq!(first.bytes.start, "🙂 İ ".len());
        let last = query
            .find(text, FindDirection::Before(first.bytes.start), true)
            .current
            .unwrap();
        assert_eq!(last.index, 2);
        assert_eq!(&text[last.bytes.clone()], "cat");
        assert!(
            query
                .find(text, FindDirection::AtOrAfter(last.bytes.end), false)
                .current
                .is_none()
        );
        assert_eq!(
            query
                .find(text, FindDirection::Selection(last.bytes), false)
                .current
                .unwrap()
                .index,
            2
        );
    }

    fn sample_matches() -> Vec<Range<usize>> {
        vec![0..3, 5..8, 12..15, 20..23]
    }

    #[test]
    fn cached_navigation_resolves_each_direction() {
        let matches = sample_matches();
        let at = |offset| find_in_matches(&matches, FindDirection::AtOrAfter(offset), false);
        assert_eq!(at(0).current.as_ref().map(|m| m.index), Some(1));
        assert_eq!(at(1).current.as_ref().map(|m| m.index), Some(2));
        assert_eq!(at(5).current.as_ref().map(|m| m.index), Some(2));
        assert_eq!(at(5).current.as_ref().map(|m| m.bytes.clone()), Some(5..8));
        assert_eq!(at(6).current.as_ref().map(|m| m.index), Some(3));
        assert_eq!(at(20).current.as_ref().map(|m| m.index), Some(4));
        assert!(at(21).current.is_none());
        assert!(at(24).current.is_none());
        assert_eq!(at(24).count, 4);

        let before = |offset| find_in_matches(&matches, FindDirection::Before(offset), false);
        assert!(before(0).current.is_none());
        assert_eq!(before(5).current.as_ref().map(|m| m.index), Some(1));
        assert_eq!(before(6).current.as_ref().map(|m| m.index), Some(2));
        assert_eq!(before(20).current.as_ref().map(|m| m.index), Some(3));
        assert_eq!(before(1000).current.as_ref().map(|m| m.index), Some(4));
        assert_eq!(before(1000).count, 4);

        let selected = find_in_matches(&matches, FindDirection::Selection(12..15), false);
        assert_eq!(selected.current.as_ref().map(|m| m.index), Some(3));
        // A selection that is not exactly a match never resolves, even
        // partially overlapping one.
        for selection in [0..8, 1..3, 4..5, 12..14, 13..15, 24..27] {
            assert!(
                find_in_matches(&matches, FindDirection::Selection(selection.clone()), false)
                    .current
                    .is_none(),
                "selection {selection:?} must not resolve"
            );
            assert!(
                find_in_matches(&matches, FindDirection::Selection(selection.clone()), true)
                    .current
                    .is_none(),
                "selection {selection:?} must not wrap either"
            );
        }
    }

    #[test]
    fn cached_navigation_wraps_in_both_directions() {
        let matches = sample_matches();
        let wrapped = find_in_matches(&matches, FindDirection::AtOrAfter(24), true)
            .current
            .unwrap();
        assert_eq!(wrapped.index, 1);
        assert_eq!(wrapped.bytes, 0..3);
        let wrapped = find_in_matches(&matches, FindDirection::Before(0), true)
            .current
            .unwrap();
        assert_eq!(wrapped.index, 4);
        assert_eq!(wrapped.bytes, 20..23);
        // Wrap does not override a match found in the requested direction.
        let found = find_in_matches(&matches, FindDirection::Before(6), true)
            .current
            .unwrap();
        assert_eq!((found.index, found.bytes), (2, 5..8));
        let found = find_in_matches(&matches, FindDirection::AtOrAfter(6), true)
            .current
            .unwrap();
        assert_eq!((found.index, found.bytes), (3, 12..15));
        // Empty cache stays empty with or without wrap.
        let empty: &[Range<usize>] = &[];
        for wrap in [false, true] {
            assert!(
                find_in_matches(empty, FindDirection::AtOrAfter(0), wrap)
                    .current
                    .is_none()
            );
            assert!(
                find_in_matches(empty, FindDirection::Before(10), wrap)
                    .current
                    .is_none()
            );
            assert!(
                find_in_matches(empty, FindDirection::Selection(0..1), wrap)
                    .current
                    .is_none()
            );
            assert_eq!(
                find_in_matches(empty, FindDirection::Before(10), wrap).count,
                0
            );
        }
    }

    #[test]
    fn cached_matches_agree_with_full_document_find() {
        let text = "cat scatter CAT cat_ café catβ cat cat";
        for whole_word in [false, true] {
            let query = FindQuery::new("cat", false, whole_word).unwrap();
            let matches = query.collect_matches(text);
            // Explicit expectations, independent of the resolver below, so
            // a shared collector/resolver regression cannot pass both sides
            // of the cross-checks that follow.
            let expected: Vec<Range<usize>> = if whole_word {
                vec![0..3, 12..15, 33..36, 37..40]
            } else {
                vec![0..3, 5..8, 12..15, 16..19, 27..30, 33..36, 37..40]
            };
            assert_eq!(matches, expected, "whole_word={whole_word}");
            assert_eq!(
                query.find(text, FindDirection::AtOrAfter(0), false).count,
                matches.len()
            );
            for offset in [0, 1, 3, 4, 11, 12, 20, text.len(), text.len() + 5] {
                for wrap in [false, true] {
                    let full = query.find(text, FindDirection::AtOrAfter(offset), wrap);
                    let cached = find_in_matches(&matches, FindDirection::AtOrAfter(offset), wrap);
                    assert_eq!(full.count, cached.count);
                    assert_eq!(
                        full.current.as_ref().map(|m| (m.index, m.bytes.clone())),
                        cached.current.as_ref().map(|m| (m.index, m.bytes.clone())),
                        "AtOrAfter({offset}) wrap={wrap} whole_word={whole_word}"
                    );
                    let full = query.find(text, FindDirection::Before(offset), wrap);
                    let cached = find_in_matches(&matches, FindDirection::Before(offset), wrap);
                    assert_eq!(
                        full.current.as_ref().map(|m| (m.index, m.bytes.clone())),
                        cached.current.as_ref().map(|m| (m.index, m.bytes.clone())),
                        "Before({offset}) wrap={wrap} whole_word={whole_word}"
                    );
                }
            }
            for range in &matches {
                let cached =
                    find_in_matches(&matches, FindDirection::Selection(range.clone()), true);
                assert_eq!(
                    cached.current.as_ref().map(|m| m.bytes.clone()),
                    Some(range.clone())
                );
            }
            assert!(
                find_in_matches(&matches, FindDirection::Selection(0..2), true)
                    .current
                    .is_none()
            );
        }
    }

    #[test]
    fn ascii_whole_word_boundary_agrees_with_unicode_word_regex() {
        // For every ASCII boundary character, the fast path must accept or
        // reject exactly like the Unicode word-character regex.
        let query = FindQuery::new("cat", true, true).unwrap();
        for code in 0u32..128 {
            let ch = char::from_u32(code).unwrap();
            let text = format!("{ch}cat{ch}");
            let expected = !WORD_CHARACTER.is_match(ch.encode_utf8(&mut [0; 4]));
            let found = query.collect_matches(&text);
            assert_eq!(
                found.len(),
                usize::from(expected),
                "boundary {ch:?} (U+{code:04X})"
            );
            if expected {
                assert_eq!(&text[found[0].clone()], "cat");
            }
        }
        // Non-ASCII word and combining characters still block the match,
        // while non-word symbols (emoji, punctuation, spaces) do not.
        let text = "catβ βcat cat\u{301} 🙂cat cat🙂 -cat- cat";
        let found = query.collect_matches(text);
        let words: Vec<&str> = found.iter().map(|range| &text[range.clone()]).collect();
        assert_eq!(words, ["cat", "cat", "cat", "cat"]);
    }

    #[test]
    fn treats_metacharacters_in_both_fields_as_text() {
        let query = FindQuery::new("a.b", true, false).unwrap();
        assert_eq!(
            query.replace_all("a.b axb A.b a.b", r"$1\"),
            Some(r"$1\ axb A.b $1\".into())
        );
        assert!(query.replace_all("axb", "x").is_none());
    }
}
