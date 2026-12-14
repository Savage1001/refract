use crate::tex::RetainedPdf;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, RenderContent, SoftMask, TransformExt,
    font::{Glyph, GlyphRun},
    hayro_cmap::BfString,
    hayro_syntax::{Pdf, PdfData},
    interpret_page,
    kurbo::{BezPath, Point, Rect, Vec2},
};
use std::{io, ops::Range, panic::AssertUnwindSafe, sync::LazyLock};

const GLYPH_LIMIT: usize = 30_000;

#[derive(Clone, Copy, Debug)]
pub struct TextBounds {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Clone, Copy, Debug)]
struct GlyphText {
    bounds: TextBounds,
    text_start: u32,
    text_len: u16,
    separator: Option<char>,
    vertical: bool,
    forward: bool,
}

static WORD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\p{L}\p{M}\p{N}]+").unwrap());

static TEX_COMMENT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\\.|%").unwrap());

pub struct TextHit {
    words: Vec<String>,
    clicked: usize,
}

impl TextHit {
    pub fn source_range(&self, line: &str) -> Option<Range<usize>> {
        let line = TEX_COMMENT
            .find_iter(line)
            .find(|token| token.as_str() == "%")
            .map_or(line, |comment| &line[..comment.start()]);
        let words: Vec<_> = WORD.find_iter(line).collect();
        let mut best = None;
        let mut best_score = 0;
        for (index, word) in words.iter().enumerate() {
            if word.as_str() != self.words[self.clicked] || line[..word.start()].ends_with('\\') {
                continue;
            }
            let left = words[..index].iter().rev().map(|word| word.as_str());
            let right = words[index + 1..].iter().map(|word| word.as_str());
            let score = 1
                + left
                    .zip(self.words[..self.clicked].iter().rev())
                    .take_while(|(source, pdf)| source == pdf)
                    .count()
                + right
                    .zip(&self.words[self.clicked + 1..])
                    .take_while(|(source, pdf)| source == pdf)
                    .count();
            if score > best_score {
                best = Some(word.range());
                best_score = score;
            } else if score == best_score {
                best = None;
            }
        }
        best
    }
}

#[derive(Clone, Debug)]
struct LineBand {
    top: f32,
    bottom: f32,
    range: Range<usize>,
}

#[derive(Default)]
pub struct TextPage {
    glyphs: Vec<GlyphText>,
    line_bands: Vec<LineBand>,
    text_buf: String,
}

impl TextPage {
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    fn glyph_text(&self, glyph: &GlyphText) -> &str {
        let start = glyph.text_start as usize;
        &self.text_buf[start..start + glyph.text_len as usize]
    }

    /// Append a glyph, extending the current line band or starting a new
    /// one at a newline separator or a significant shift across the line
    /// from the previous glyph (vertical for horizontal text, horizontal
    /// for vertical text). Each band keeps the minimum `top` and maximum
    /// `bottom` of its glyphs, so the bands partition `glyphs` in order.
    fn push_glyph(&mut self, glyph: GlyphText) {
        let index = self.glyphs.len();
        let bounds = glyph.bounds;
        let starts_line = glyph.separator == Some('\n')
            || self.glyphs.last().is_some_and(|previous| {
                let (shift, height) = if glyph.vertical {
                    (
                        (bounds.left + bounds.right - previous.bounds.left - previous.bounds.right)
                            .abs()
                            / 2.,
                        (bounds.right - bounds.left)
                            .max(previous.bounds.right - previous.bounds.left),
                    )
                } else {
                    (
                        (bounds.top + bounds.bottom - previous.bounds.top - previous.bounds.bottom)
                            .abs()
                            / 2.,
                        (bounds.bottom - bounds.top)
                            .max(previous.bounds.bottom - previous.bounds.top),
                    )
                };
                shift > height * 0.5
            });
        match self.line_bands.last_mut() {
            Some(band) if !starts_line => {
                band.top = band.top.min(bounds.top);
                band.bottom = band.bottom.max(bounds.bottom);
                band.range.end = index + 1;
            }
            _ => self.line_bands.push(LineBand {
                top: bounds.top,
                bottom: bounds.bottom,
                range: index..index + 1,
            }),
        }
        self.glyphs.push(glyph);
    }

    pub fn caret(&self, x: f32, y: f32, allow_outside: bool) -> Option<usize> {
        let (index, glyph) = self.glyph_at(x, y, allow_outside)?;
        Some(Self::caret_for(index, glyph, x, y))
    }

    fn caret_for(index: usize, glyph: &GlyphText, x: f32, y: f32) -> usize {
        let bounds = glyph.bounds;
        let past_midpoint = if glyph.vertical {
            y >= (bounds.top + bounds.bottom) / 2.
        } else {
            x >= (bounds.left + bounds.right) / 2.
        };
        index + usize::from(past_midpoint == glyph.forward)
    }

    pub fn word_at(&self, x: f32, y: f32) -> Option<TextHit> {
        let (index, glyph) = self.glyph_at(x, y, false)?;
        self.word_at_index(index, glyph)
    }

    fn word_at_index(&self, index: usize, glyph: &GlyphText) -> Option<TextHit> {
        let start = (0..=index)
            .rev()
            .find(|&i| self.glyphs[i].separator == Some('\n'))
            .unwrap_or(0);
        let end = (index + 1..self.len())
            .find(|&i| self.glyphs[i].separator == Some('\n'))
            .unwrap_or(self.len());
        let row = self.text(start..end);
        let prefix = self.text(start..index);
        let offset = prefix.len()
            + usize::from(
                glyph.separator == Some(' ')
                    && !prefix.is_empty()
                    && !prefix.ends_with(char::is_whitespace)
                    && !self.glyph_text(glyph).starts_with(char::is_whitespace),
            );
        let words: Vec<_> = WORD.find_iter(&row).collect();
        let clicked = words
            .iter()
            .position(|word| word.range().contains(&offset))?;
        let first = clicked.saturating_sub(4);
        let last = (clicked + 5).min(words.len());
        Some(TextHit {
            words: words[first..last]
                .iter()
                .map(|word| word.as_str().to_owned())
                .collect(),
            clicked: clicked - first,
        })
    }

    /// Whether a glyph beats the current best: strictly closer, or equally
    /// close with an earlier glyph index (the linear scan's `min_by` tie rule).
    fn is_better(
        best: Option<(usize, &GlyphText)>,
        best_distance: f32,
        index: usize,
        distance: f32,
    ) -> bool {
        match best {
            None => true,
            Some((best_index, _)) => {
                distance.total_cmp(&best_distance) == std::cmp::Ordering::Less
                    || (distance.total_cmp(&best_distance) == std::cmp::Ordering::Equal
                        && index < best_index)
            }
        }
    }

    fn glyph_at(&self, x: f32, y: f32, allow_outside: bool) -> Option<(usize, &GlyphText)> {
        let point = |glyph: &GlyphText| {
            let bounds = glyph.bounds;
            let dx = (bounds.left - x).max(x - bounds.right).max(0.);
            let dy = (bounds.top - y).max(y - bounds.bottom).max(0.);
            dx * dx + dy * dy
        };
        let squared_gap = |band: &LineBand| {
            let gap = (band.top - y).max(y - band.bottom).max(0.);
            gap * gap
        };
        let mut best: Option<(usize, &GlyphText)> = None;
        let mut best_distance = f32::INFINITY;
        // Only bands whose squared vertical gap is zero can contain a
        // zero-distance glyph: bands spanning `y`, plus bands a tiny
        // distance away whose gap squares to zero in `f32` just as a
        // glyph's own `dy` would. Scanning those in glyph order finds the
        // first (winning) zero-distance glyph without widening the search.
        for band in &self.line_bands {
            if squared_gap(band) != 0. {
                continue;
            }
            for (offset, glyph) in self.glyphs[band.range.clone()].iter().enumerate() {
                let index = band.range.start + offset;
                let distance = point(glyph);
                if distance == 0. {
                    return Some((index, glyph));
                }
                if allow_outside && Self::is_better(best, best_distance, index, distance) {
                    best = Some((index, glyph));
                    best_distance = distance;
                }
            }
        }
        if !allow_outside {
            return None;
        }
        // No zero-distance glyph exists. Seed the best distance from the
        // band with the smallest vertical gap (unless a zero-gap band
        // already seeded it), then scan the remaining bands once in glyph
        // order, pruning any band whose squared vertical gap exceeds the
        // best distance found: no glyph there can match or beat it, since
        // its distance is at least its squared gap. The nearest glyph
        // overall may sit in such a band rather than on the overlapping
        // line, because a small vertical gap can beat a large horizontal
        // one. Ties keep the earliest glyph, as the linear scan's `min_by`
        // did, including ties against the seed band found out of order.
        let seed = if best.is_none() {
            let mut seed: Option<usize> = None;
            let mut seed_gap = f32::INFINITY;
            for (band_index, band) in self.line_bands.iter().enumerate() {
                let gap = (band.top - y).max(y - band.bottom).max(0.);
                if gap.total_cmp(&seed_gap) == std::cmp::Ordering::Less {
                    seed = Some(band_index);
                    seed_gap = gap;
                }
            }
            seed
        } else {
            None
        };
        if let Some(band_index) = seed {
            let band = &self.line_bands[band_index];
            for (offset, glyph) in self.glyphs[band.range.clone()].iter().enumerate() {
                let index = band.range.start + offset;
                let distance = point(glyph);
                if Self::is_better(best, best_distance, index, distance) {
                    best = Some((index, glyph));
                    best_distance = distance;
                }
            }
        }
        for (band_index, band) in self.line_bands.iter().enumerate() {
            let gap = squared_gap(band);
            if Some(band_index) == seed || gap == 0. || (best.is_some() && gap > best_distance) {
                continue;
            }
            for (offset, glyph) in self.glyphs[band.range.clone()].iter().enumerate() {
                let index = band.range.start + offset;
                let distance = point(glyph);
                if Self::is_better(best, best_distance, index, distance) {
                    best = Some((index, glyph));
                    best_distance = distance;
                }
            }
        }
        best
    }

    pub fn bounds(&self, range: Range<usize>) -> impl Iterator<Item = TextBounds> + '_ {
        self.glyphs[bounded_range(range, self.len())]
            .iter()
            .map(|glyph| glyph.bounds)
    }

    pub fn text(&self, range: Range<usize>) -> String {
        let mut text = String::new();
        for glyph in &self.glyphs[bounded_range(range, self.len())] {
            if let Some(separator) = glyph.separator
                && !text.is_empty()
                && (separator == '\n' || !text.ends_with(char::is_whitespace))
                && !self.glyph_text(glyph).starts_with(char::is_whitespace)
            {
                text.push(separator);
            }
            text.push_str(self.glyph_text(glyph));
        }
        text
    }
}

fn bounded_range(range: Range<usize>, limit: usize) -> Range<usize> {
    let end = range.end.min(limit);
    range.start.min(end)..end
}

pub fn retained_page_text(document: &RetainedPdf, index: u32) -> io::Result<TextPage> {
    page_text_from_data(document.pdf_data()?, index)
}

fn page_text_from_data(data: PdfData, index: u32) -> io::Result<TextPage> {
    // The backing data is immutable and each call owns its parser state.
    std::panic::catch_unwind(AssertUnwindSafe(move || extract(data, index)))
        .unwrap_or_else(|_| Err(invalid_pdf()))
}

fn extract(data: PdfData, index: u32) -> io::Result<TextPage> {
    let pdf = Pdf::new(data).map_err(|_| invalid_pdf())?;
    page_text_from_pdf(&pdf, index)
}

/// Text of one page, read from an already-parsed PDF. Used by
/// [`retained_page_text`] and by the cached-document workers (the
/// portable workers and the Windows hayro worker), so lazy per-page
/// extraction reuses one parse instead of re-parsing per page.
pub fn page_text_from_pdf(pdf: &Pdf, index: u32) -> io::Result<TextPage> {
    let page = pdf.pages().get(index as usize).ok_or_else(invalid_pdf)?;
    let (width, height) = page.render_dimensions();
    if width <= 0. || height <= 0. || !width.is_finite() || !height.is_finite() {
        return Err(invalid_pdf());
    }
    let (width, height) = (f64::from(width), f64::from(height));
    let cache = InterpreterCache::new();
    let settings = InterpreterSettings {
        render_content: RenderContent::PAGE,
        ..InterpreterSettings::default()
    };
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0., 0., width, height),
        &cache,
        pdf.xref(),
        settings,
    );
    let mut extractor = Extractor {
        page_width: width,
        page_height: height,
        result: TextPage::default(),
        previous: None,
    };
    interpret_page(page, &mut context, &mut extractor);
    Ok(extractor.result)
}

fn invalid_pdf() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Could not read text from the PDF",
    )
}

struct GlyphPosition {
    origin: Point,
    advance: Vec2,
    em: f64,
}

struct Extractor {
    page_width: f64,
    page_height: f64,
    result: TextPage,
    previous: Option<GlyphPosition>,
}

impl Device<'_> for Extractor {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        for glyph in run.glyphs() {
            if self.result.len() >= GLYPH_LIMIT {
                break;
            }
            let unicode = glyph.as_unicode();
            let text_len = match &unicode {
                Some(BfString::Char(character)) => character.len_utf8(),
                Some(BfString::String(text)) => text
                    .char_indices()
                    .nth(32)
                    .map_or(text.len(), |(end, _)| end),
                None => '�'.len_utf8(),
            };
            if text_len == 0 {
                continue;
            }
            let advance = match &**glyph {
                Glyph::Outline(glyph) => glyph.advance_width(),
                Glyph::Type3(glyph) => glyph.advance_width(),
            };
            let advance = f64::from(advance.unwrap_or(500.)).clamp(100., 4000.);
            let transform = props.transform * glyph.transform();
            let origin = transform * Point::ZERO;
            let direction = transform * Point::new(advance, 0.) - origin;
            let em = (transform * Point::new(0., 1000.) - origin).hypot();
            if !em.is_finite() || em == 0. || !direction.hypot().is_finite() {
                continue;
            }
            let bounds = transform.transform_rect_bbox(Rect::new(0., -200., advance, 850.));
            let bounds = TextBounds {
                left: normalized(bounds.x0 / self.page_width),
                right: normalized(bounds.x1 / self.page_width),
                top: normalized(bounds.y0 / self.page_height),
                bottom: normalized(bounds.y1 / self.page_height),
            };
            if !(bounds.left < bounds.right && bounds.top < bounds.bottom) {
                continue;
            }
            let separator = self.previous.as_ref().and_then(|previous| {
                let offset = origin - previous.origin;
                let length = previous.advance.hypot();
                if length == 0. {
                    return None;
                }
                let direction = previous.advance / length;
                let along_line = offset.dot(direction);
                let across_line = offset.cross(direction).abs();
                let em = em.max(previous.em);
                if across_line > em * 0.6 || along_line < -em * 0.5 {
                    Some('\n')
                } else if along_line - length > em * 0.16 {
                    Some(' ')
                } else {
                    None
                }
            });
            let vertical = direction.y.abs() > direction.x.abs();
            let forward = if vertical {
                direction.y >= 0.
            } else {
                direction.x >= 0.
            };
            let text_start = self.result.text_buf.len();
            match &unicode {
                Some(BfString::Char(character)) => self.result.text_buf.push(*character),
                Some(BfString::String(text)) => self.result.text_buf.push_str(&text[..text_len]),
                None => self.result.text_buf.push('�'),
            }
            self.result.push_glyph(GlyphText {
                bounds,
                text_start: text_start as u32,
                text_len: text_len as u16,
                separator,
                vertical,
                forward,
            });
            self.previous = Some(GlyphPosition {
                origin,
                advance: direction,
                em,
            });
        }
    }
}

fn normalized(value: f64) -> f32 {
    value.clamp(0., 1.) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::disk_pdf_fixture;
    use std::sync::Arc;

    fn glyph(
        page: &mut TextPage,
        character: char,
        left: f32,
        top: f32,
        separator: Option<char>,
    ) -> GlyphText {
        let text_start = page.text_buf.len() as u32;
        page.text_buf.push(character);
        GlyphText {
            bounds: TextBounds {
                left,
                top,
                right: left + 0.04,
                bottom: top + 0.08,
            },
            text_start,
            text_len: character.len_utf8() as u16,
            separator,
            vertical: false,
            forward: true,
        }
    }

    fn add_line(page: &mut TextPage, words: &[&str], top: f32) {
        let mut left = 0.10;
        for (word_index, word) in words.iter().enumerate() {
            if word_index > 0 {
                left += 0.04;
            }
            for (char_index, character) in word.chars().enumerate() {
                let separator = if char_index > 0 {
                    None
                } else if word_index > 0 {
                    Some(' ')
                } else if page.is_empty() {
                    None
                } else {
                    Some('\n')
                };
                let new_glyph = glyph(page, character, left, top, separator);
                page.push_glyph(new_glyph);
                left += 0.04;
            }
        }
    }

    fn multiline_page() -> TextPage {
        let mut page = TextPage::default();
        add_line(&mut page, &["alpha", "beta"], 0.10);
        add_line(&mut page, &["gamma"], 0.30);
        add_line(&mut page, &["delta", "epsilon"], 0.50);
        page
    }

    fn linear_glyph_at(page: &TextPage, x: f32, y: f32, allow_outside: bool) -> Option<usize> {
        let point = |glyph: &GlyphText| {
            let bounds = glyph.bounds;
            let dx = (bounds.left - x).max(x - bounds.right).max(0.);
            let dy = (bounds.top - y).max(y - bounds.bottom).max(0.);
            dx * dx + dy * dy
        };
        page.glyphs
            .iter()
            .enumerate()
            .filter(|(_, glyph)| allow_outside || point(glyph) == 0.)
            .min_by(|(_, left), (_, right)| point(left).total_cmp(&point(right)))
            .map(|(index, _)| index)
    }

    fn linear_caret(page: &TextPage, x: f32, y: f32, allow_outside: bool) -> Option<usize> {
        let index = linear_glyph_at(page, x, y, allow_outside)?;
        Some(TextPage::caret_for(index, &page.glyphs[index], x, y))
    }

    fn linear_word_at(page: &TextPage, x: f32, y: f32) -> Option<(Vec<String>, usize)> {
        let index = linear_glyph_at(page, x, y, false)?;
        page.word_at_index(index, &page.glyphs[index])
            .map(|hit| (hit.words, hit.clicked))
    }

    fn assert_matches_linear_scan_at(page: &TextPage, x: f32, y: f32) {
        for allow_outside in [false, true] {
            assert_eq!(
                page.glyph_at(x, y, allow_outside).map(|(index, _)| index),
                linear_glyph_at(page, x, y, allow_outside),
                "glyph_at({x}, {y}, {allow_outside})"
            );
            assert_eq!(
                page.caret(x, y, allow_outside),
                linear_caret(page, x, y, allow_outside),
                "caret({x}, {y}, {allow_outside})"
            );
        }
        assert_eq!(
            page.word_at(x, y).map(|hit| (hit.words, hit.clicked)),
            linear_word_at(page, x, y),
            "word_at({x}, {y})"
        );
    }

    fn assert_matches_linear_scan(page: &TextPage) {
        let xs = [
            -0.25, 0., 0.07, 0.10, 0.12, 0.14, 0.24, 0.30, 0.33, 0.5, 0.85, 0.99, 1.25, 2.,
        ];
        let ys = [
            -0.25, 0., 0.10, 0.14, 0.18, 0.24, 0.30, 0.34, 0.38, 0.44, 0.50, 0.54, 0.58, 0.7, 0.99,
            1.25,
        ];
        for &y in &ys {
            for &x in &xs {
                assert_matches_linear_scan_at(page, x, y);
            }
        }
    }

    #[test]
    fn line_bands_split_at_newlines_and_cover_every_glyph() {
        let page = multiline_page();
        let ranges: Vec<_> = page
            .line_bands
            .iter()
            .map(|band| band.range.clone())
            .collect();
        assert_eq!(ranges, vec![0..9, 9..14, 14..26]);
        for (band, top) in page.line_bands.iter().zip([0.10, 0.30, 0.50]) {
            let glyphs = &page.glyphs[band.range.clone()];
            assert_eq!(
                band.top,
                glyphs
                    .iter()
                    .map(|glyph| glyph.bounds.top)
                    .fold(f32::INFINITY, f32::min)
            );
            assert_eq!(
                band.bottom,
                glyphs
                    .iter()
                    .map(|glyph| glyph.bounds.bottom)
                    .fold(f32::NEG_INFINITY, f32::max)
            );
            assert_eq!(band.top, top);
            assert_eq!(band.bottom, top + 0.08);
        }
    }

    #[test]
    fn line_bands_split_when_vertical_position_shifts_without_newline() {
        let mut page = TextPage::default();
        let new_glyph = glyph(&mut page, 'a', 0.10, 0.10, None);
        page.push_glyph(new_glyph);
        let new_glyph = glyph(&mut page, 'b', 0.14, 0.10, None);
        page.push_glyph(new_glyph);
        let new_glyph = glyph(&mut page, 'c', 0.10, 0.30, None);
        page.push_glyph(new_glyph);
        let new_glyph = glyph(&mut page, 'd', 0.14, 0.30, None);
        page.push_glyph(new_glyph);
        let ranges: Vec<_> = page
            .line_bands
            .iter()
            .map(|band| band.range.clone())
            .collect();
        assert_eq!(ranges, vec![0..2, 2..4]);
        assert_matches_linear_scan(&page);
    }

    #[test]
    fn line_bands_keep_vertical_columns_together() {
        let mut page = TextPage::default();
        for (character, left, top) in [
            ('a', 0.30, 0.10),
            ('b', 0.30, 0.18),
            ('c', 0.30, 0.26),
            ('d', 0.10, 0.10),
        ] {
            let mut new_glyph = glyph(&mut page, character, left, top, None);
            new_glyph.vertical = true;
            page.push_glyph(new_glyph);
        }
        let ranges: Vec<_> = page
            .line_bands
            .iter()
            .map(|band| band.range.clone())
            .collect();
        assert_eq!(ranges, vec![0..3, 3..4]);
        assert_matches_linear_scan(&page);
    }

    #[test]
    fn hit_testing_matches_linear_scan_on_multiline_page() {
        assert_matches_linear_scan(&multiline_page());
    }

    #[test]
    fn hit_testing_matches_linear_scan_when_lines_are_out_of_y_order() {
        let mut page = TextPage::default();
        add_line(&mut page, &["delta", "epsilon"], 0.50);
        add_line(&mut page, &["alpha", "beta"], 0.10);
        add_line(&mut page, &["gamma"], 0.30);
        assert_matches_linear_scan(&page);
    }

    #[test]
    fn hit_testing_matches_linear_scan_on_empty_page() {
        let page = TextPage::default();
        assert!(page.line_bands.is_empty());
        assert_matches_linear_scan(&page);
        assert!(page.glyph_at(0.5, 0.5, true).is_none());
        assert_eq!(page.caret(0.5, 0.5, true), None);
        assert!(page.word_at(0.5, 0.5).is_none());
    }

    #[test]
    fn allow_outside_nearest_glyph_may_be_below_a_short_overlapping_line() {
        let mut page = TextPage::default();
        add_line(&mut page, &["alpha"], 0.10);
        add_line(&mut page, &["abcdefghij", "klmnopqrst"], 0.30);
        assert_matches_linear_scan_at(&page, 0.85, 0.14);
        assert_matches_linear_scan_at(&page, 0.85, 0.24);
        let (index, glyph) = page.glyph_at(0.85, 0.14, true).unwrap();
        assert_eq!(Some(index), linear_glyph_at(&page, 0.85, 0.14, true));
        assert_eq!(glyph.bounds.top, 0.30);
    }

    #[test]
    fn tiny_gap_that_squares_to_zero_still_hits_the_earlier_glyph() {
        let mut page = TextPage::default();
        let new_glyph = glyph(&mut page, 'a', 0.10, 1e-23, None);
        page.push_glyph(new_glyph);
        let new_glyph = glyph(&mut page, 'b', 0.10, 0., Some('\n'));
        page.push_glyph(new_glyph);
        assert_matches_linear_scan_at(&page, 0.12, 0.);
        for allow_outside in [false, true] {
            assert_eq!(
                page.glyph_at(0.12, 0., allow_outside)
                    .map(|(index, _)| index),
                Some(0)
            );
        }
    }

    #[test]
    fn allow_outside_tie_keeps_earliest_glyph_when_seed_band_is_later() {
        // Both glyphs are exactly 5/32 from (0.5, 0.25): the first in glyph
        // order is 5/32 away vertically, the second (in the band with the
        // smaller vertical gap, so seeded first) is 3/32 vertically and
        // 4/32 horizontally. The tie must keep the earlier glyph.
        let mut page = TextPage::default();
        page.text_buf.push_str("ab");
        page.push_glyph(GlyphText {
            bounds: TextBounds {
                left: 0.48,
                top: 0.03125,
                right: 0.52,
                bottom: 0.09375,
            },
            text_start: 0,
            text_len: 1,
            separator: None,
            vertical: false,
            forward: true,
        });
        page.push_glyph(GlyphText {
            bounds: TextBounds {
                left: 0.335,
                top: 0.34375,
                right: 0.375,
                bottom: 0.40625,
            },
            text_start: 1,
            text_len: 1,
            separator: Some('\n'),
            vertical: false,
            forward: true,
        });
        assert_matches_linear_scan_at(&page, 0.5, 0.25);
        let (index, glyph) = page.glyph_at(0.5, 0.25, true).unwrap();
        assert_eq!(index, 0);
        assert_eq!(page.glyph_text(glyph), "a");
    }

    #[test]
    fn extracts_text_and_geometry_from_a_compiled_page() {
        let resources = "<< /Font << /F1 5 0 R >> >>";
        let stream = "BT /F1 12 Tf 20 150 Td (Text selection) Tj 0 -20 Td (Second line) Tj ET\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources {resources} /Contents 4 0 R >>"
            ),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        let bytes = crate::pdf_test_fixture::document(&objects);
        let snapshot = disk_pdf_fixture(&bytes).unwrap();
        let memory_page = retained_page_text(&RetainedPdf::Bytes(Arc::new(bytes)), 0).unwrap();
        let disk_page = retained_page_text(&snapshot, 0).unwrap();
        for page in [memory_page, disk_page] {
            assert_eq!(page.text(0..page.len()), "Text selection\nSecond line");
            assert_eq!(page.line_bands.len(), 2);
            assert_eq!(page.line_bands[0].range.start, 0);
            assert_eq!(page.line_bands[0].range.end, page.line_bands[1].range.start);
            assert_eq!(page.line_bands[1].range.end, page.len());
            let first = page.bounds(0..1).next().unwrap();
            assert!(first.left >= 0.09 && first.left <= 0.11);
            assert!(first.top >= 0.15 && first.bottom <= 0.30);
            let y = (first.top + first.bottom) / 2.;
            assert_eq!(page.caret(first.left + 0.0001, y, false), Some(0));
            assert_eq!(page.caret(0.99, 0.99, false), None);
            let hit = page.word_at(first.right - 0.0001, y).unwrap();
            assert_eq!(
                hit.source_range("Text elsewhere, then Text selection"),
                Some(21..25)
            );
            assert_eq!(hit.source_range("Text selection, Text selection"), None);
            assert_eq!(
                hit.source_range(r"\emph{Text} % Text selection"),
                Some(6..10)
            );
            assert_eq!(hit.source_range(r"\% Text selection"), Some(3..7));
            assert!(page.word_at(0.99, 0.99).is_none());
        }
    }
}
