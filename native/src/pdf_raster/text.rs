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

struct GlyphText {
    bounds: TextBounds,
    text: String,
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

#[derive(Default)]
pub struct TextPage {
    glyphs: Vec<GlyphText>,
}

impl TextPage {
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    pub fn caret(&self, x: f32, y: f32, allow_outside: bool) -> Option<usize> {
        let (index, nearest) = self.glyph_at(x, y, allow_outside)?;
        let bounds = nearest.bounds;
        let past_midpoint = if nearest.vertical {
            y >= (bounds.top + bounds.bottom) / 2.
        } else {
            x >= (bounds.left + bounds.right) / 2.
        };
        Some(index + usize::from(past_midpoint == nearest.forward))
    }

    pub fn word_at(&self, x: f32, y: f32) -> Option<TextHit> {
        let (index, glyph) = self.glyph_at(x, y, false)?;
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
                    && !glyph.text.starts_with(char::is_whitespace),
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

    fn glyph_at(&self, x: f32, y: f32, allow_outside: bool) -> Option<(usize, &GlyphText)> {
        let point = |glyph: &GlyphText| {
            let bounds = glyph.bounds;
            let dx = (bounds.left - x).max(x - bounds.right).max(0.);
            let dy = (bounds.top - y).max(y - bounds.bottom).max(0.);
            dx * dx + dy * dy
        };
        self.glyphs
            .iter()
            .enumerate()
            .filter(|(_, glyph)| allow_outside || point(glyph) == 0.)
            .min_by(|(_, left), (_, right)| point(left).total_cmp(&point(right)))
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
                && !glyph.text.starts_with(char::is_whitespace)
            {
                text.push(separator);
            }
            text.push_str(&glyph.text);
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
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'_>>, _: BlendMode) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        for glyph in run.glyphs() {
            if self.result.len() >= GLYPH_LIMIT {
                break;
            }
            let mut text = match glyph.as_unicode() {
                Some(BfString::Char(character)) => character.to_string(),
                Some(BfString::String(text)) => text,
                None => "�".into(),
            };
            if let Some((end, _)) = text.char_indices().nth(32) {
                text.truncate(end);
            }
            if text.is_empty() {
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
            self.result.glyphs.push(GlyphText {
                bounds,
                text,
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
