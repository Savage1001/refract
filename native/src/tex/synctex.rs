use super::{
    TexToolchain, build_file, check_preview_cancel, invalid, lock_build_directory,
    process::query_process, recorder_path, remove_outputs, tool_path, validate_input,
    write_transfer,
};
use crate::{
    Project,
    file_hash::{FileStamp, STABLE_STAMP_AGE, file_stamp},
    project_entries::checked_project_directory,
    valid_project_component,
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

mod gzip;

const NO_MATCH: &str = "No matching source or PDF position";

/// Why a SyncTeX query produced no fields. The unicode-source fallback in
/// `forward` keys off `NoMatch` itself, never off an error message.
#[derive(Debug)]
enum QueryError {
    NoMatch,
    Failure(io::Error),
}

impl From<io::Error> for QueryError {
    fn from(error: io::Error) -> Self {
        Self::Failure(error)
    }
}

impl QueryError {
    fn into_io(self) -> io::Error {
        match self {
            Self::NoMatch => io::Error::new(io::ErrorKind::NotFound, NO_MATCH),
            Self::Failure(error) => error,
        }
    }
}
pub(super) const MAX_SYNC_BYTES: u64 = 64 * 1024 * 1024;
const UNICODE_ALIAS: &str = "refract-sync-source.tex";

/// Turn pdfTeX's uncompressed output into the same single gzip stream
/// consumed by the index and the external SyncTeX tool. Never replace
/// another output or expose a partially written map.
pub(super) fn compress_output(output: &Path, cancel: &AtomicBool) -> io::Result<()> {
    check_preview_cancel(cancel)?;
    let mut source = build_file(&output.join("main.synctex"))?;
    let size = source.metadata()?.len();
    if size == 0 || size > MAX_SYNC_BYTES {
        return Err(invalid("Unexpected SyncTeX output size"));
    }
    write_transfer(&output.join("main.synctex.gz"), false, |file| {
        gzip::encode(&mut source, size as usize, file, cancel)?;
        if source.metadata()?.len() != size {
            return Err(invalid("SyncTeX output changed during compression"));
        }
        check_preview_cancel(cancel)
    })?;
    drop(source);
    remove_outputs(output, ["main.synctex"])
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfPosition {
    pub page: u32,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourcePosition {
    pub file: String,
    pub line: u32,
}

/// One record of a SyncTeX page. Coordinates stay in the file's raw units
/// until a query converts them with the index transform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncKind {
    /// `[`: opens a vertical box.
    Box,
    /// `(`: opens a horizontal box.
    Paren,
    /// `v`: an empty vertical box.
    VBox,
    /// `h`: an empty horizontal box.
    HBox,
    /// `r`: a rule.
    Rule,
    /// `x`: a character.
    Char,
    /// `k`: a kern.
    Kern,
    /// `g`: glue.
    Glue,
    /// `$`: a math glyph or group anchor.
    Math,
}

impl SyncKind {
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            b'[' => Self::Box,
            b'(' => Self::Paren,
            b'v' => Self::VBox,
            b'h' => Self::HBox,
            b'r' => Self::Rule,
            b'x' => Self::Char,
            b'k' => Self::Kern,
            b'g' => Self::Glue,
            b'$' => Self::Math,
            _ => return None,
        })
    }

    /// Glyph records that confidently identify a text line.
    fn is_glyph(self) -> bool {
        matches!(self, Self::Char | Self::Math)
    }

    /// Forward-search preference among confident records: a glyph beats a
    /// math anchor, which beats a rule. Spacing and structural records
    /// (kern, glue, empty and enclosing boxes) carry no rank: a line whose
    /// only exact-line records are those defers to the CLI, which resolves
    /// blank lines from adjacent text.
    fn forward_rank(self) -> Option<u8> {
        match self {
            Self::Char => Some(0),
            Self::Math => Some(1),
            Self::Rule => Some(2),
            Self::Box | Self::Paren | Self::VBox | Self::HBox | Self::Kern | Self::Glue => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SyncNode {
    kind: SyncKind,
    tag: u32,
    line: i64,
    page: u32,
    h: i64,
    v: i64,
    w: i64,
    height: i64,
    depth: i64,
    /// Nesting depth of this record (`[`/`(` ancestors).
    level: usize,
    /// Index one past this node's subtree in the flat node list. For a leaf
    /// this is its own index + 1; for an open box it is set by its close record.
    end: usize,
}

/// Parsed, queryable form of one `main.synctex.gz`.
///
/// Coordinates in the file are raw scaled points. A record's `(h, v)` is its
/// reference point measured from the page's top-left corner, in big points
/// after conversion; a box occupies `y` in `[v - height, v + depth]` and
/// `x` in `[h, h + width]`. Conversion matches the `synctex` CLI: raw values
/// are multiplied by `Unit * Magnification / 1000` (halving them out at the
/// usual `Unit:1`/`Magnification:1000`), divided by 65536, and scaled from
/// TeX points to PDF big points by 72/72.27. The `X/Y Offset` preamble
/// fields are raw units scaled only by `Unit`; a `Post scriptum`
/// magnification or offset (as appended by `synctex update`) overrides them.
pub struct SyncTexIndex {
    inputs: HashMap<u32, String>,
    normalized_inputs: HashMap<u32, String>,
    nodes: Vec<SyncNode>,
    scale: f64,
    x_offset: f64,
    y_offset: f64,
}

type ParseResult<T> = io::Result<T>;

fn unsupported_sync_data<T>() -> ParseResult<T> {
    Err(invalid("Unsupported or invalid SyncTeX data"))
}

impl SyncTexIndex {
    /// Parse a gzipped SyncTeX stream (the contents of `main.synctex.gz`),
    /// bounded by MAX_SYNC_BYTES of decompressed data.
    fn parse<R: Read>(reader: R) -> ParseResult<Self> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum State {
            Header,
            Content,
            Postamble,
            PostScriptum,
        }

        // Bound the decompressed stream itself, so one huge line cannot
        // allocate past the limit before the total below is checked.
        let mut buffered = BufReader::new(GzDecoder::new(reader).take(MAX_SYNC_BYTES + 1));
        let mut inputs: HashMap<u32, String> = HashMap::new();
        let mut nodes: Vec<SyncNode> = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut page: Option<u32> = None;
        let mut state = State::Header;
        let mut seen_version = false;
        let mut seen_content = false;
        let mut seen_postamble = false;
        let mut magnification: i64 = 1000;
        let mut unit: i64 = 1;
        let mut x_offset_raw: i64 = 0;
        let mut y_offset_raw: i64 = 0;
        let mut post_magnification: Option<f64> = None;
        let mut post_offsets: [Option<f64>; 2] = [None, None];
        let mut last_h: Option<i64> = None;
        let mut last_v: Option<i64> = None;

        let mut line: Vec<u8> = Vec::new();
        let mut total: u64 = 0;
        loop {
            line.clear();
            let read = buffered.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > MAX_SYNC_BYTES {
                return Err(invalid("SyncTeX data is too large"));
            }
            let without_newline = line.strip_suffix(b"\n").unwrap_or(&line);
            let body = without_newline
                .strip_suffix(b"\r")
                .unwrap_or(without_newline);
            let text_str = decode_line(body)?;
            let text = text_str.as_str();

            if !seen_version {
                if text.trim().is_empty() {
                    continue;
                }
                let Some(version) = text.strip_prefix("SyncTeX Version:") else {
                    return unsupported_sync_data();
                };
                let major = version
                    .trim()
                    .split('.')
                    .next()
                    .and_then(|part| part.trim().parse::<u32>().ok());
                if major != Some(1) {
                    return unsupported_sync_data();
                }
                seen_version = true;
                continue;
            }

            if let Some((tag, path)) = parse_input_record(text) {
                inputs.insert(tag, path);
                continue;
            }

            match state {
                State::Header => {
                    if text == "Content:" {
                        state = State::Content;
                        seen_content = true;
                        last_h = None;
                        last_v = None;
                    } else if let Some(value) = text.strip_prefix("Magnification:") {
                        magnification = parse_positive(value)?;
                    } else if let Some(value) = text.strip_prefix("Unit:") {
                        unit = parse_positive(value)?;
                    } else if let Some(value) = text.strip_prefix("X Offset:") {
                        x_offset_raw = parse_raw_offset(value)?;
                    } else if let Some(value) = text.strip_prefix("Y Offset:") {
                        y_offset_raw = parse_raw_offset(value)?;
                    } else if text
                        .strip_prefix("Output:")
                        .is_some_and(|value| value.trim() != "pdf")
                    {
                        return unsupported_sync_data();
                    }
                }
                State::Content => {
                    if text == "Postamble:" {
                        if page.is_some() || !stack.is_empty() {
                            return unsupported_sync_data();
                        }
                        state = State::Postamble;
                        seen_postamble = true;
                    } else if text.is_empty() || text.starts_with('!') {
                        // Byte-offset records only anchor into the stream.
                        continue;
                    } else if let Some(rest) = text.strip_prefix('{') {
                        if page.is_some() {
                            return unsupported_sync_data();
                        }
                        page = Some(parse_page(rest)?);
                        last_h = None;
                        last_v = None;
                    } else if let Some(rest) = text.strip_prefix('}') {
                        if Some(parse_page(rest)?) != page || !stack.is_empty() {
                            return unsupported_sync_data();
                        }
                        page = None;
                    } else {
                        let Some(&first) = text.as_bytes().first() else {
                            continue;
                        };
                        match first {
                            b'[' | b'(' => {
                                let node = parse_node_record(
                                    SyncKind::from_byte(first).unwrap(),
                                    &text[1..],
                                    page,
                                    stack.len(),
                                    &mut last_h,
                                    &mut last_v,
                                )?;
                                let index = nodes.len();
                                nodes.push(node);
                                stack.push(index);
                            }
                            b']' | b')' => {
                                if text.len() != 1 {
                                    return unsupported_sync_data();
                                }
                                let expected = if first == b']' {
                                    SyncKind::Box
                                } else {
                                    SyncKind::Paren
                                };
                                let Some(open) = stack.pop() else {
                                    return unsupported_sync_data();
                                };
                                if nodes[open].kind != expected {
                                    return unsupported_sync_data();
                                }
                                nodes[open].end = nodes.len();
                            }
                            b'v' | b'h' | b'r' | b'x' | b'k' | b'g' | b'$' => {
                                let mut node = parse_node_record(
                                    SyncKind::from_byte(first).unwrap(),
                                    &text[1..],
                                    page,
                                    stack.len(),
                                    &mut last_h,
                                    &mut last_v,
                                )?;
                                node.end = nodes.len() + 1;
                                nodes.push(node);
                            }
                            _ => return unsupported_sync_data(),
                        }
                    }
                }
                State::Postamble => {
                    if text == "Post scriptum:" {
                        state = State::PostScriptum;
                    }
                }
                State::PostScriptum => {
                    if let Some(value) = text.strip_prefix("Magnification:") {
                        let extra: f64 = value.trim().parse().map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data")
                        })?;
                        if !extra.is_finite() || extra <= 0. {
                            return unsupported_sync_data();
                        }
                        post_magnification = Some(extra);
                    } else if let Some(value) = text.strip_prefix("X Offset:") {
                        post_offsets[0] = Some(parse_postscript_offset(value)?);
                    } else if let Some(value) = text.strip_prefix("Y Offset:") {
                        post_offsets[1] = Some(parse_postscript_offset(value)?);
                    }
                }
            }
        }

        if !seen_version || !seen_content || !seen_postamble || page.is_some() || !stack.is_empty()
        {
            return unsupported_sync_data();
        }

        // TeX points to PDF big points. Node coordinates carry the file's
        // magnification; offsets do not (see the type-level note).
        let point_to_big = 72. / 72.27;
        let base = unit as f64 / 65_536. * point_to_big;
        let scale = post_magnification.unwrap_or(1.) * base * magnification as f64 / 1000.;
        if !scale.is_finite() || scale <= 0. {
            return unsupported_sync_data();
        }
        let offset_points = |raw: i64, post: Option<f64>| match post {
            // Postscriptum offsets are stored in scaled points.
            Some(sp) => sp / 65_536. * point_to_big,
            None => raw as f64 * base,
        };
        let x_offset = offset_points(x_offset_raw, post_offsets[0]);
        let y_offset = offset_points(y_offset_raw, post_offsets[1]);
        if !x_offset.is_finite() || !y_offset.is_finite() {
            return unsupported_sync_data();
        }
        let normalized_inputs = inputs
            .iter()
            .map(|(tag, path)| (*tag, normalize_sync_path(path)))
            .collect();
        Ok(Self {
            inputs,
            normalized_inputs,
            nodes,
            scale,
            x_offset,
            y_offset,
        })
    }

    /// The PDF position of the first typeset material for `line` of `file`.
    ///
    /// `file` may be the path exactly as recorded in the SyncTeX header or a
    /// project-relative path such as `sections/résumé.tex`; both are matched
    /// after normalizing separators and `.`/`..` components (case-folded on
    /// Windows). When more than one input tag matches, the result is `None`
    /// so the caller can defer to the CLI instead of guessing between them.
    /// Only glyph, math, and rule records count as a match; a line whose
    /// exact records are only spacing or structural (for example the blank
    /// line after a paragraph, which carries the paragraph-ending kern)
    /// also returns `None` for the CLI to resolve.
    pub fn forward(&self, file: &str, line: u32) -> Option<PdfPosition> {
        self.forward_with_matched_input(file, line)
            .map(|(position, _)| position)
    }

    /// [`Self::forward`] plus the recorded input path that matched, so
    /// callers matching by project-relative suffix can verify the selected
    /// input really is their validated file before trusting the position.
    pub(crate) fn forward_with_matched_input(
        &self,
        file: &str,
        line: u32,
    ) -> Option<(PdfPosition, String)> {
        if line == 0 {
            return None;
        }
        let (tag, input) = self.matching_input(file)?;
        let mut best: Option<(u8, &SyncNode)> = None;
        for node in &self.nodes {
            if node.tag != tag || node.line != i64::from(line) {
                continue;
            }
            let Some(rank) = node.kind.forward_rank() else {
                continue;
            };
            if best.as_ref().is_none_or(|(rank_best, _)| rank < *rank_best) {
                best = Some((rank, node));
                if rank == 0 {
                    break;
                }
            }
        }
        let node = best?.1;
        let (x, y) = self.point(node);
        if node.page == 0 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        Some((
            PdfPosition {
                page: node.page,
                x,
                y,
            },
            input,
        ))
    }

    /// The source position for a click at big-point `(x, y)` from the page's
    /// top-left corner: the nearest glyph inside the tightest enclosing box
    /// on the page, or the nearest glyph on the page when no box encloses
    /// the point. Spacing and structural records never anchor a result: if
    /// the tightest enclosing box contains no glyph, the result is `None`
    /// so the caller defers to the CLI rather than jumping to whatever
    /// structural line happens to enclose the click.
    ///
    /// The returned file is the path exactly as recorded in the SyncTeX
    /// header; callers must still run project-containment validation.
    pub fn reverse(&self, page: u32, x: f64, y: f64) -> Option<SourcePosition> {
        if page == 0 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        if let Some(box_index) = self.tightest_enclosing_box(page, x, y) {
            let end = self.nodes[box_index].end;
            return self.nearest_source(box_index + 1..end, page, x, y);
        }
        self.nearest_source(0..self.nodes.len(), page, x, y)
    }

    fn matching_input(&self, file: &str) -> Option<(u32, String)> {
        let query = normalize_sync_path(file);
        if query.is_empty() {
            return None;
        }
        // An exact recorded path beats a project-relative suffix match, and
        // ambiguity at either level (the same file input under two tags, or
        // two inputs sharing the suffix) defers to the CLI: picking by hash
        // iteration order or shortest suffix can select an input outside
        // the project or the wrong inclusion of a repeated file.
        let mut exact: Option<u32> = None;
        let mut suffix: Option<u32> = None;
        // Suffix ambiguity is tracked across the whole loop rather than
        // bailing early: an exact match seen later in iteration order must
        // still win over multiple suffix matches seen earlier.
        let mut ambiguous_suffix = false;
        for (tag, path) in &self.normalized_inputs {
            if *path == query {
                if exact.is_some() {
                    return None;
                }
                exact = Some(*tag);
            } else if path.len() > query.len()
                && path.ends_with(&query)
                && path.as_bytes().get(path.len() - query.len() - 1) == Some(&b'/')
            {
                if suffix.is_some() {
                    ambiguous_suffix = true;
                }
                suffix = Some(*tag);
            }
        }
        let tag = exact.or_else(|| (!ambiguous_suffix).then_some(suffix).flatten())?;
        Some((tag, self.inputs.get(&tag)?.clone()))
    }

    fn point(&self, node: &SyncNode) -> (f64, f64) {
        (
            node.h as f64 * self.scale + self.x_offset,
            node.v as f64 * self.scale + self.y_offset,
        )
    }

    /// `(left, top, right, bottom)` in big points from the top-left corner.
    fn rect(&self, node: &SyncNode) -> (f64, f64, f64, f64) {
        let left = node.h as f64 * self.scale + self.x_offset;
        let right = left + node.w as f64 * self.scale;
        let reference = node.v as f64 * self.scale + self.y_offset;
        let top = reference - node.height as f64 * self.scale;
        let bottom = reference + node.depth as f64 * self.scale;
        (
            left.min(right),
            top.min(bottom),
            left.max(right),
            top.max(bottom),
        )
    }

    fn source(&self, node: &SyncNode) -> Option<SourcePosition> {
        let line = u32::try_from(node.line).ok().filter(|line| *line >= 1)?;
        let file = self.inputs.get(&node.tag)?.clone();
        if file.is_empty() {
            return None;
        }
        Some(SourcePosition { file, line })
    }

    fn has_source(&self, node: &SyncNode) -> bool {
        u32::try_from(node.line).is_ok_and(|line| line >= 1)
            && self
                .inputs
                .get(&node.tag)
                .is_some_and(|file| !file.is_empty())
    }

    fn tightest_enclosing_box(&self, page: u32, x: f64, y: f64) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut best_key = (
            f64::INFINITY,
            std::cmp::Reverse(usize::MAX),
            std::cmp::Reverse(usize::MAX),
        );
        for (index, node) in self.nodes.iter().enumerate() {
            // Only container boxes have descendants to search; a leaf box
            // (`v`/`h`/`r`) has an empty subtree range and would force a
            // needless CLI fallback when it tightly overlaps the click.
            if node.page != page
                || !matches!(node.kind, SyncKind::Box | SyncKind::Paren)
                || node.w <= 0
                || node.height < 0
                || node.depth < 0
                || node
                    .height
                    .checked_add(node.depth)
                    .is_none_or(|extent| extent <= 0)
            {
                continue;
            }
            let (left, top, right, bottom) = self.rect(node);
            if x < left || x > right || y < top || y > bottom {
                continue;
            }
            let key = (
                (right - left) * (bottom - top),
                std::cmp::Reverse(node.level),
                std::cmp::Reverse(index),
            );
            if key < best_key {
                best_key = key;
                best = Some(index);
            }
        }
        best
    }

    fn nearest_source(
        &self,
        range: std::ops::Range<usize>,
        page: u32,
        x: f64,
        y: f64,
    ) -> Option<SourcePosition> {
        let mut best: Option<((f64, usize), &SyncNode)> = None;
        for index in range {
            let node = &self.nodes[index];
            if node.page != page || !node.kind.is_glyph() || !self.has_source(node) {
                continue;
            }
            let key = (rect_distance(self.rect(node), x, y), index);
            if best.as_ref().is_none_or(|(best_key, _)| key < *best_key) {
                best = Some((key, node));
            }
        }
        best.and_then(|(_, node)| self.source(node))
    }
}

fn rect_distance(rect: (f64, f64, f64, f64), x: f64, y: f64) -> f64 {
    let (left, top, right, bottom) = rect;
    let dx = if x < left {
        left - x
    } else if x > right {
        x - right
    } else {
        0.
    };
    let dy = if y < top {
        top - y
    } else if y > bottom {
        y - bottom
    } else {
        0.
    };
    dx.hypot(dy)
}

fn parse_positive(value: &str) -> ParseResult<i64> {
    let parsed: i64 = value
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data"))?;
    if parsed <= 0 {
        return unsupported_sync_data();
    }
    Ok(parsed)
}

fn parse_raw_offset(value: &str) -> ParseResult<i64> {
    value
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data"))
}

fn parse_page(value: &str) -> ParseResult<u32> {
    let page: u32 = value
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data"))?;
    if page == 0 {
        return unsupported_sync_data();
    }
    Ok(page)
}

fn parse_input_record(text: &str) -> Option<(u32, String)> {
    let rest = text.strip_prefix("Input:")?;
    let (tag, path) = rest.split_once(':')?;
    if tag.is_empty() || !tag.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let tag = tag.parse().ok()?;
    if path.is_empty() {
        return None;
    }
    Some((tag, path.to_owned()))
}

fn parse_coordinate(value: &str, last: &mut Option<i64>) -> ParseResult<i64> {
    if value == "=" {
        // Compressed point: the second coordinate repeats the last full one
        // in this stream (the first is compressed the same way by some writers).
        return last
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data"));
    }
    let parsed: i64 = value
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data"))?;
    *last = Some(parsed);
    Ok(parsed)
}

fn parse_node_record(
    kind: SyncKind,
    payload: &str,
    page: Option<u32>,
    level: usize,
    last_h: &mut Option<i64>,
    last_v: &mut Option<i64>,
) -> ParseResult<SyncNode> {
    let page = page
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "SyncTeX node outside a page"))?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data");
    let (link, rest) = payload.split_once(':').ok_or_else(invalid)?;
    let mut link_parts = link.split(',');
    let tag: u32 = link_parts
        .next()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    let line: i64 = link_parts
        .next()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    // A column may follow the line in extended writers; it does not narrow
    // the line-level queries this index answers.
    if let Some(extra) = link_parts.next() {
        extra.trim().parse::<i64>().map_err(|_| invalid())?;
        if link_parts.next().is_some() {
            return Err(invalid());
        }
    }
    let (position, sizes) = match rest.split_once(':') {
        Some((position, sizes)) => (position, Some(sizes)),
        None => (rest, None),
    };
    let (h_text, v_text) = position.split_once(',').ok_or_else(invalid)?;
    let h = parse_coordinate(h_text, last_h)?;
    let v = parse_coordinate(v_text, last_v)?;
    let (mut w, mut height, mut depth) = (0i64, 0i64, 0i64);
    if let Some(sizes) = sizes {
        let mut values = sizes.split(',').map(str::trim);
        w = values
            .next()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())?;
        if let Some(value) = values.next() {
            height = value.parse().map_err(|_| invalid())?;
        }
        if let Some(value) = values.next() {
            depth = value.parse().map_err(|_| invalid())?;
        }
        if values.next().is_some() {
            return Err(invalid());
        }
    }
    Ok(SyncNode {
        kind,
        tag,
        line,
        page,
        h,
        v,
        w,
        height,
        depth,
        level,
        end: usize::MAX,
    })
}

/// Scaled points per named unit in a postscriptum offset dimension.
fn postscript_unit_scale(unit: &str) -> Option<f64> {
    Some(match unit {
        "in" => 72.27 * 65_536.,
        "cm" => 72.27 * 65_536. / 2.54,
        "mm" => 72.27 * 65_536. / 25.4,
        "pt" => 65_536.,
        "bp" => 72.27 / 72. * 65_536.,
        "pc" => 12. * 65_536.,
        "sp" => 1.,
        "dd" => 1238. / 1157. * 65_536.,
        "cc" => 14856. / 1157. * 65_536.,
        "nd" => 685. / 642. * 65_536.,
        "nc" => 1370. / 107. * 65_536.,
        _ => return None,
    })
}

fn parse_postscript_offset(value: &str) -> ParseResult<f64> {
    let value = value.trim();
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid SyncTeX data");
    let (number, unit) = value
        .split_at_checked(value.len().checked_sub(2).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    let number: f64 = number.trim().parse().map_err(|_| invalid())?;
    let scale = postscript_unit_scale(unit).ok_or_else(invalid)?;
    let parsed = number * scale;
    if !parsed.is_finite() {
        return Err(invalid());
    }
    Ok(parsed)
}

fn normalize_sync_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let replaced = path.replace('\\', "/");
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if cfg!(windows) {
        joined.to_lowercase()
    } else {
        joined
    }
}

struct CachedSyncIndex {
    path: PathBuf,
    stamp: FileStamp,
    hash: [u8; 32],
    recorded_at: SystemTime,
    index: Arc<SyncTexIndex>,
}

type SyncIndexCache = Mutex<VecDeque<CachedSyncIndex>>;

const SYNC_INDEX_CACHE_CAPACITY: usize = 4;

static SYNC_INDEX_CACHE: SyncIndexCache = Mutex::new(VecDeque::new());

fn cached_index(path: &Path) -> Option<Arc<SyncTexIndex>> {
    cached_index_in(&SYNC_INDEX_CACHE, path)
}

fn hash_compressed_file(file: &mut File) -> Option<[u8; 32]> {
    if file.metadata().ok()?.len() > MAX_SYNC_BYTES {
        return None;
    }
    file.rewind().ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut limited = (&mut *file).take(MAX_SYNC_BYTES + 1);
    if io::copy(&mut limited, &mut hasher).ok()? > MAX_SYNC_BYTES {
        return None;
    }
    Some(*hasher.finalize().as_bytes())
}

/// The index for `path` (the canonical `main.synctex.gz`), reusing a cached
/// parse while its `FileStamp` is unchanged and settled past
/// `STABLE_STAMP_AGE`. Unsettled entries re-verify the compressed bytes with
/// BLAKE3 before reuse so same-length, same-tick rebuilds cannot serve a stale
/// index. Returns `None` on any failure so callers fall back to the CLI.
fn cached_index_in(cache: &SyncIndexCache, path: &Path) -> Option<Arc<SyncTexIndex>> {
    // Reject a linked file at the given path before canonicalizing it into
    // the cache key; the canonical handle is then rechecked by `build_file`.
    drop(build_file(path).ok()?);
    let canonical = path.canonicalize().ok()?;
    let mut file = build_file(&canonical).ok()?;
    let recorded_at = SystemTime::now();
    let stamp = file_stamp(&file).ok()?;
    let candidate = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(position) = guard
            .iter()
            .position(|entry| entry.path == canonical && entry.stamp == stamp)
        {
            let settled = guard[position]
                .recorded_at
                .duration_since(stamp.latest())
                .is_ok_and(|age| age >= STABLE_STAMP_AGE);
            if settled {
                let entry = guard.remove(position)?;
                let index = Arc::clone(&entry.index);
                guard.push_back(entry);
                return Some(index);
            }
            Some((guard[position].hash, Arc::clone(&guard[position].index)))
        } else {
            None
        }
    };
    let hash = hash_compressed_file(&mut file)?;
    let stamp_after_hash = file_stamp(&file).ok()?;
    if let Some((expected_hash, index)) = candidate
        && hash == expected_hash
        && stamp_after_hash == stamp
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(position) = guard
            .iter()
            .position(|entry| entry.path == canonical && entry.stamp == stamp && entry.hash == hash)
        {
            let mut entry = guard.remove(position)?;
            entry.recorded_at = recorded_at;
            guard.push_back(entry);
        }
        return Some(index);
    }
    file.rewind().ok()?;
    let index = Arc::new(SyncTexIndex::parse(&mut file).ok()?);
    if stamp_after_hash == stamp && file_stamp(&file).is_ok_and(|after| after == stamp) {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|entry| entry.path != canonical);
        guard.push_back(CachedSyncIndex {
            path: canonical,
            stamp,
            hash,
            recorded_at,
            index: Arc::clone(&index),
        });
        while guard.len() > SYNC_INDEX_CACHE_CAPACITY {
            guard.pop_front();
        }
    }
    Some(index)
}

pub fn forward(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    file: &str,
    line: u32,
    cancel: &AtomicBool,
) -> io::Result<PdfPosition> {
    let file = match crate::ProjectFilePath::new(file) {
        Ok(path) if !path.is_root() => path.to_string(),
        _ => return Err(invalid("Invalid source position")),
    };
    if file.contains(['\r', '\n']) || !(1..=10_000_000).contains(&line) {
        return Err(invalid("Invalid source position"));
    }
    let dir = checked_project_directory(projects_dir, project)?;
    validate_input(&dir, &file)?;
    let output = dir.join(".refract-build");
    let _lock = lock_build_directory(&output)?;
    let pdf = sync_output(&output)?;
    if !cancel.load(Ordering::Relaxed)
        && let Some(index) = cached_index(&pdf.with_extension("synctex.gz"))
    {
        // Recorded inputs can also be project-relative, or reached through
        // an alias of `dir` (e.g. /var vs /private/var), in which case the
        // absolute recorder query misses and the project-relative retry
        // matches. A suffix retry can also select an external input that
        // merely shares the relative path, so the matched recorded input
        // must resolve back to the validated project file before its
        // position is trusted; otherwise the CLI path below decides.
        let recorded = recorder_path(&dir, &file).to_string_lossy().into_owned();
        for query in [recorded.as_str(), file.as_str()] {
            if let Some((position, input)) = index.forward_with_matched_input(query, line)
                && recorded_input_matches(&dir, &input, &file)
            {
                return Ok(position);
            }
        }
    }
    let selection = match forward_query(toolchain, &dir, &file, line, &pdf, cancel) {
        Ok(fields) => fields,
        Err(QueryError::NoMatch) if !file.is_ascii() => {
            unicode_forward(toolchain, &dir, &file, line, &pdf, cancel)?
        }
        Err(error) => return Err(error.into_io()),
    };
    pdf_position(&selection)
}

pub fn reverse(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    position: PdfPosition,
    cancel: &AtomicBool,
) -> io::Result<SourcePosition> {
    if !(1..=1_000_000).contains(&position.page)
        || !(0. ..=1_000_000.).contains(&position.x)
        || !(0. ..=1_000_000.).contains(&position.y)
    {
        return Err(invalid("Invalid PDF position"));
    }
    let dir = checked_project_directory(projects_dir, project)?;
    let output = dir.join(".refract-build");
    let _lock = lock_build_directory(&output)?;
    let pdf = sync_output(&output)?;
    if !cancel.load(Ordering::Relaxed)
        && let Some(index) = cached_index(&pdf.with_extension("synctex.gz"))
        && let Some(source) = index.reverse(position.page, position.x, position.y)
        && let Ok(checked) = checked_source_position(&dir, &source.file, source.line)
    {
        return Ok(checked);
    }
    let mut argument = OsString::from(format!("{}:{}:{}:", position.page, position.x, position.y));
    argument.push(tool_path(&pdf));
    let fields = query(
        toolchain,
        &dir,
        ["edit".into(), "-o".into(), argument],
        cancel,
    )
    .map_err(QueryError::into_io)?;
    source_position(&dir, &fields)
}

fn sync_output(dir: &Path) -> io::Result<PathBuf> {
    let pdf = dir.join("main.pdf");
    for path in [&pdf, &dir.join("main.synctex.gz")] {
        build_file(path).map_err(|_| invalid("Invalid synchronization data"))?;
    }
    Ok(pdf)
}

fn forward_query(
    toolchain: &TexToolchain,
    dir: &Path,
    file: &str,
    line: u32,
    pdf: &Path,
    cancel: &AtomicBool,
) -> Result<HashMap<String, String>, QueryError> {
    query(
        toolchain,
        dir,
        [
            "view".into(),
            "-i".into(),
            format!("{line}:0:{file}").into(),
            "-o".into(),
            tool_path(pdf).as_os_str().to_owned(),
        ],
        cancel,
    )
}

fn query(
    toolchain: &TexToolchain,
    dir: &Path,
    arguments: impl IntoIterator<Item = OsString>,
    cancel: &AtomicBool,
) -> Result<HashMap<String, String>, QueryError> {
    let executable = toolchain.sync_executable();
    let mut command = Command::new(tool_path(&executable));
    command.current_dir(tool_path(dir)).args(arguments);
    let output = query_process(command, cancel, Duration::from_secs(15), 1024 * 1024)?;
    fields(&output)
}

fn fields(output: &[u8]) -> Result<HashMap<String, String>, QueryError> {
    let mut found = false;
    let mut result = HashMap::new();
    for bytes in output.split(|byte| *byte == b'\n') {
        let text = decode_line(bytes.strip_suffix(b"\r").unwrap_or(bytes))?;
        if text == "SyncTeX result begin" {
            found = true;
        } else if found {
            if text == "SyncTeX result end" {
                return Ok(result);
            }
            if let Some((key, value)) = text.split_once(':')
                && !key.is_empty()
            {
                result
                    .entry(key.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
        }
    }
    Err(QueryError::NoMatch)
}

fn pdf_position(fields: &HashMap<String, String>) -> io::Result<PdfPosition> {
    let page = fields
        .get("Page")
        .and_then(|page| page.trim().parse::<u32>().ok())
        .filter(|page| *page >= 1);
    let coordinate = |key| {
        fields
            .get(key)
            .and_then(|number| number.trim().parse::<f64>().ok())
            .filter(|number| number.is_finite())
    };
    match (page, coordinate("x"), coordinate("y")) {
        (Some(page), Some(x), Some(y)) => Ok(PdfPosition { page, x, y }),
        _ => Err(invalid("Invalid SyncTeX result")),
    }
}

fn source_position(dir: &Path, fields: &HashMap<String, String>) -> io::Result<SourcePosition> {
    let input = fields
        .get("Input")
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("Invalid SyncTeX result"))?;
    let line = fields
        .get("Line")
        .and_then(|line| line.trim().parse::<u32>().ok())
        .filter(|line| *line >= 1)
        .ok_or_else(|| invalid("Invalid SyncTeX result"))?;
    checked_source_position(dir, input, line)
}

/// Whether a recorded SyncTeX input resolves to the validated project file
/// `file` under `dir`. The recorded path is joined to `dir` (or taken
/// absolute) with its `.`/`..` components preserved for the filesystem to
/// resolve: lexically collapsing `..` first would misresolve
/// `alias/../file` when `alias` is a symlink to a directory elsewhere.
/// Only canonical-path equality with the validated file counts; any
/// resolution failure defers to the CLI. On Windows any `..` component
/// defers immediately, because Win32 normalization collapses it before
/// following the symlink.
fn recorded_input_matches(dir: &Path, recorded: &str, file: &str) -> bool {
    // Win32 path normalization collapses `..` lexically before following
    // symlinks, so canonicalization there cannot be trusted to resolve
    // `alias/../file` physically; defer those inputs to the CLI outright.
    #[cfg(windows)]
    if Path::new(recorded)
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return false;
    }
    let expected = recorder_path(dir, file);
    let resolved = if Path::new(recorded).is_absolute() {
        PathBuf::from(recorded)
    } else {
        dir.join(recorded)
    };
    match (resolved.canonicalize(), expected.canonicalize()) {
        (Ok(resolved), Ok(expected)) => resolved == expected,
        _ => false,
    }
}

/// Project-containment validation shared by the CLI result and the in-memory
/// index: the recorded input must resolve inside `dir` to a non-link file.
fn checked_source_position(dir: &Path, input: &str, line: u32) -> io::Result<SourcePosition> {
    let source = recorder_path(dir, input);
    let root = tool_path(dir);
    let relative = if let Ok(relative) = source.strip_prefix(root) {
        relative.to_path_buf()
    } else if cfg!(windows)
        && root.components().count() < source.components().count()
        && root.components().zip(source.components()).all(|(a, b)| {
            a.as_os_str().to_string_lossy().to_lowercase()
                == b.as_os_str().to_string_lossy().to_lowercase()
        })
    {
        source
            .components()
            .skip(root.components().count())
            .collect()
    } else {
        return Err(invalid("SyncTeX source is outside the project"));
    };
    let file = relative
        .to_str()
        .ok_or_else(|| invalid("Invalid SyncTeX result"))?
        .replace('\\', "/");
    if !file.split('/').all(valid_project_component) || file.contains(['\r', '\n']) {
        return Err(invalid("SyncTeX source is outside the project"));
    }
    validate_input(dir, &file)?;
    let has_parent = Path::new(input)
        .components()
        .any(|component| component == std::path::Component::ParentDir);
    if has_parent && (cfg!(windows) || !recorded_input_matches(dir, input, &file)) {
        return Err(invalid("SyncTeX source is outside the project"));
    }
    Ok(SourcePosition { file, line })
}

fn unicode_forward(
    toolchain: &TexToolchain,
    dir: &Path,
    file: &str,
    line: u32,
    pdf: &Path,
    cancel: &AtomicBool,
) -> io::Result<HashMap<String, String>> {
    let source = build_file(&pdf.with_extension("synctex.gz"))?;
    if source.metadata()?.len() > MAX_SYNC_BYTES {
        return Err(invalid("SyncTeX data is too large"));
    }
    let scratch = tempfile::Builder::new()
        .prefix("refract-synctex-query-")
        .tempdir()?;
    let data = File::create_new(scratch.path().join("main.synctex.gz"))?;
    let mut compressed = GzEncoder::new(data, Compression::fast());
    let input = BufReader::new(GzDecoder::new(source).take(MAX_SYNC_BYTES + 1));
    rewrite_unicode_source(input, &mut compressed, dir, file)?;
    compressed.finish()?;
    let pdf_path = scratch.path().join("main.pdf");
    File::create_new(&pdf_path)?;
    let canonical_pdf = pdf_path.canonicalize()?;
    forward_query(toolchain, dir, UNICODE_ALIAS, line, &canonical_pdf, cancel)
        .map_err(QueryError::into_io)
}

fn rewrite_unicode_source(
    mut reader: impl BufRead,
    mut writer: impl Write,
    dir: &Path,
    file: &str,
) -> io::Result<()> {
    let mut rewritten = false;
    let mut line = Vec::new();
    let mut total = 0u64;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_SYNC_BYTES {
            return Err(invalid("SyncTeX data is too large"));
        }
        if let Some(data) = line.strip_prefix(b"Input:")
            && let Some(separator) = data.iter().position(|byte| *byte == b':')
            && separator > 0
            && data[..separator].iter().all(u8::is_ascii_digit)
        {
            let path_start = 6 + separator + 1;
            let path_end = line
                .iter()
                .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
                .map_or(path_start, |last| (last + 1).max(path_start));
            let input = decode_line(&line[path_start..path_end])?;
            if recorded_input_matches(dir, &input, file) {
                writer.write_all(&line[..path_start])?;
                writer.write_all(UNICODE_ALIAS.as_bytes())?;
                writer.write_all(&line[path_end..])?;
                rewritten = true;
                continue;
            }
        }
        writer.write_all(&line)?;
    }
    if rewritten {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, NO_MATCH))
    }
}

fn decode_line(bytes: &[u8]) -> io::Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_owned()),
        #[cfg(windows)]
        Err(_) => decode_windows_ansi(bytes),
        #[cfg(not(windows))]
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    }
}

#[cfg(windows)]
fn decode_windows_ansi(bytes: &[u8]) -> io::Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Globalization::{CP_ACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};

    let length = i32::try_from(bytes.len()).map_err(|_| invalid("SyncTeX output is too large"))?;
    // Windows first measures the converted line, then writes to that many UTF-16 code units.
    let count = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            length,
            null_mut(),
            0,
        )
    };
    if count == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut wide = vec![0; count as usize];
    if unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            length,
            wide.as_mut_ptr(),
            count,
        )
    } != count
    {
        return Err(io::Error::last_os_error());
    }
    String::from_utf16(&wide).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn takes_the_first_result_and_rejects_incomplete_output() {
        let output =
            b"SyncTeX result begin\r\nPage:2\r\nx:21.5\r\ny:34\r\nPage:3\r\nSyncTeX result end\r\n";
        assert_eq!(
            pdf_position(&fields(output).unwrap()).unwrap(),
            PdfPosition {
                page: 2,
                x: 21.5,
                y: 34.
            }
        );
        assert!(matches!(
            fields(b"SyncTeX result begin\nPage:1\n").unwrap_err(),
            QueryError::NoMatch
        ));
        assert_eq!(
            QueryError::NoMatch.into_io().kind(),
            io::ErrorKind::NotFound
        );
        let bad = fields(b"SyncTeX result begin\nPage:1\nx:NaN\ny:32\nSyncTeX result end").unwrap();
        assert!(pdf_position(&bad).is_err());
    }

    #[test]
    fn resolves_unicode_source_paths_and_rejects_external_files() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("project");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("résumé.tex"), "Paper").unwrap();
        fs::write(profile.path().join("outside.tex"), "Outside").unwrap();
        let local = fields(
            "SyncTeX result begin\nInput:./résumé.tex\nLine:2\nSyncTeX result end".as_bytes(),
        )
        .unwrap();
        assert_eq!(
            source_position(&dir.canonicalize().unwrap(), &local).unwrap(),
            SourcePosition {
                file: "résumé.tex".into(),
                line: 2
            }
        );
        let outside =
            fields(b"SyncTeX result begin\nInput:../outside.tex\nLine:1\nSyncTeX result end")
                .unwrap();
        assert!(source_position(&dir.canonicalize().unwrap(), &outside).is_err());
    }

    /// Unmodified pdfTeX output for a two-page document whose first text is
    /// on line 3 of page 1, a second paragraph on line 6, and a third on
    /// line 8 of page 2. Paths are fixture strings; queries match them as
    /// project-relative suffixes on any machine.
    const REAL_FIXTURE: &str = r#"SyncTeX Version:1
Input:1:C:/Users/example/project/./main.tex
Input:2:c:/texmf-dist/tex/latex/base/article.cls
Input:3:c:/texmf-dist/tex/latex/base/size10.clo
Input:4:c:/texmf-dist/tex/latex/l3kernel/l3backend-pdftex.def
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
!479
{1
[1,7:4736286,46220574:26673152,41484288,0
[1,7:8799518,46220574:22609920,40435712,0
[1,7:8799518,6571294:22609920,786432,0
(1,7:8799518,6571294:22609920,0,0
h1,7:8799518,6571294:22609920,0,0
)
]
[1,7:8799518,44254494:22609920,36044800,0
(1,4:8799518,8865054:22609920,455111,127431
h1,3:8799518,8865054:983040,0,0
x1,3:11162458,8865054
g1,3:11380911,8865054
x1,3:12400362,8865054
g1,3:12618815,8865054
x1,3:13747494,8865054
k1,4:31409438,8865054:17661944
g1,4:31409438,8865054
)
(1,7:8799518,13380845:22609920,455111,0
h1,6:8799518,13380845:983040,0,0
x1,6:10519840,13380845
x1,6:10974951,13380845
x1,6:11504700,13380845
g1,6:11723153,13380845
x1,6:12742604,13380845
g1,6:12961057,13380845
x1,6:14346417,13380845
k1,7:31409438,13380845:17063021
g1,7:31409438,13380845
)
]
(1,7:8799518,46220574:22609920,422343,0
(1,7:8799518,46220574:22609920,422343,0
k1,7:19940638,46220574:11141120
x1,7:20268319,46220574
k1,7:31409438,46220574:11141119
)
)
]
]
!954
}1
!8
{2
[1,9:4736286,46220574:26673152,41484288,0
[1,9:8799518,46220574:22609920,40435712,0
[1,9:8799518,6571294:22609920,786432,0
(1,9:8799518,6571294:22609920,0,0
h1,9:8799518,6571294:22609920,0,0
)
]
[1,9:8799518,44254494:22609920,36044800,0
(1,9:8799518,8865054:22609920,447828,127431
h1,8:8799518,8865054:983040,0,0
x1,8:10228568,8865054
x1,8:11156996,8865054
g1,8:11375449,8865054
x1,8:11630312,8865054
x1,8:12085423,8865054
x1,8:12394899,8865054
g1,8:12613352,8865054
x1,8:13942280,8865054
k1,9:31409438,8865054:17467158
g1,9:31409438,8865054
)
]
(1,9:8799518,46220574:22609920,422343,0
(1,9:8799518,46220574:22609920,422343,0
k1,9:19940638,46220574:11141120
x1,9:20268319,46220574
k1,9:31409438,46220574:11141119
)
)
]
]
!727
}2
Input:5:C:/Users/example/project/./main.aux
Postamble:
Count:64
!24
Post scriptum:
"#;

    const UNICODE_FIXTURE: &str = r#"SyncTeX Version:1
Input:1:C:/project/sections/résumé.tex
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
[1,1:4736286,46220574:26673152,41484288,0
(1,1:8799518,8865054:22609920,455111,127431
x1,1:11162458,8865054
x1,1:12400362,=
)
]
}1
Postamble:
Count:5
Post scriptum:
"#;

    fn gzip_sync_text(text: &str) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn sync_index(text: &str) -> SyncTexIndex {
        SyncTexIndex::parse(std::io::Cursor::new(gzip_sync_text(text))).unwrap()
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 0.01,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn parses_real_synctex_coordinates() {
        let index = sync_index(REAL_FIXTURE);
        // Values are the `synctex view` results for this output, in big
        // points from the page's top-left corner.
        let first = index.forward("main.tex", 3).unwrap();
        assert_eq!(first.page, 1);
        assert_close(first.x, 169.689255);
        assert_close(first.y, 134.764618);
        assert_eq!(index.forward("./main.tex", 3), Some(first));

        let lower = index.forward("main.tex", 6).unwrap();
        assert_eq!(lower.page, 1);
        assert_close(lower.x, 159.920319);
        assert_close(lower.y, 203.412689);

        let second_page = index.forward("main.tex", 8).unwrap();
        assert_eq!(second_page.page, 2);
        assert_close(second_page.x, 155.492462);
        assert_close(second_page.y, 134.764618);

        assert_eq!(index.forward("main.tex", 999), None);
        assert_eq!(index.forward("missing.tex", 3), None);
        assert_eq!(index.forward("main.tex", 0), None);
        // Line 4 is the blank line after the first paragraph: its only
        // exact-line records are the paragraph-ending kern and glue, so
        // the fast path defers to the CLI, which jumps to the next text.
        assert_eq!(index.forward("main.tex", 4), None);
    }

    #[test]
    fn reverse_finds_the_tightest_box_and_nearest_leaf() {
        let index = sync_index(REAL_FIXTURE);
        let at_first_char = index.reverse(1, 169.689255, 134.764618).unwrap();
        assert_eq!(at_first_char.line, 3);
        assert!(
            at_first_char.file.ends_with("main.tex"),
            "{}",
            at_first_char.file
        );

        // Inside the first line's box but between glyphs.
        let between = index.reverse(1, 200., 132.).unwrap();
        assert_eq!(between.line, 3);

        let on_second_page = index.reverse(2, 155.492462, 134.764618).unwrap();
        assert_eq!(on_second_page.line, 8);

        // In the margin: the nearest glyph on the page anchors the result,
        // not the structural box that happens to enclose the corner.
        let margin = index.reverse(1, 10., 10.).unwrap();
        assert!(margin.file.ends_with("main.tex"), "{}", margin.file);
        assert_eq!(margin.line, 3);
        // Just above the first paragraph (inside the page box, above every
        // text line): the first text line, as the CLI resolves it.
        let above = index.reverse(1, 150., 115.).unwrap();
        assert_eq!(above.line, 3);

        assert_eq!(index.reverse(99, 100., 100.), None);
        assert_eq!(index.reverse(1, f64::NAN, 100.), None);
    }

    #[test]
    fn forward_matches_unicode_project_relative_paths() {
        let index = sync_index(UNICODE_FIXTURE);
        let forward = index.forward("sections/résumé.tex", 1).unwrap();
        assert_eq!(forward.page, 1);
        assert_close(forward.x, 169.689255);
        assert_close(forward.y, 134.764618);
        assert_eq!(index.forward("./sections/résumé.tex", 1), Some(forward));
        assert_eq!(index.forward("sections\\résumé.tex", 1), Some(forward));
        assert_eq!(
            index.forward("C:/project/sections/résumé.tex", 1),
            Some(forward)
        );

        // The second glyph uses a compressed second coordinate (`=`).
        let reversed = index.reverse(1, forward.x, forward.y).unwrap();
        assert_eq!(reversed.file, "C:/project/sections/résumé.tex");
        assert_eq!(reversed.line, 1);
        let second_glyph = index.reverse(1, 190.35, 134.764618).unwrap();
        assert_eq!(second_glyph.line, 1);
    }

    #[test]
    fn magnification_scales_coordinates_like_the_cli() {
        // With \mag1200 the CLI reports the unmagnified raw values of the
        // fixture scaled by 1200/1000.
        let magnified =
            sync_index(&UNICODE_FIXTURE.replace("Magnification:1000", "Magnification:1200"));
        let position = magnified.forward("sections/résumé.tex", 1).unwrap();
        assert_close(position.x, 169.689255 * 1.2);
        assert_close(position.y, 134.764618 * 1.2);
    }

    #[test]
    fn ambiguous_input_matches_defer_to_the_cli() {
        // The same file input under two tags (a repeated \input): neither
        // inclusion may be guessed from hash iteration order.
        let repeated = UNICODE_FIXTURE.replace(
            "Input:1:C:/project/sections/résumé.tex\n",
            "Input:1:C:/project/sections/résumé.tex\nInput:6:C:/project/./sections/résumé.tex\n",
        );
        let index = sync_index(&repeated);
        assert_eq!(index.forward("sections/résumé.tex", 1), None);
        assert_eq!(index.forward("C:/project/sections/résumé.tex", 1), None);

        // Two different inputs sharing the project-relative suffix: the
        // suffix alone cannot tell which one the editor file is.
        let shadowed = UNICODE_FIXTURE.replace(
            "Input:1:C:/project/sections/résumé.tex\n",
            "Input:1:C:/project/sections/résumé.tex\nInput:7:C:/other/sections/résumé.tex\n",
        );
        let index = sync_index(&shadowed);
        assert_eq!(index.forward("sections/résumé.tex", 1), None);
        // The exact recorded path still resolves through the validated tag.
        assert!(index.forward("C:/other/sections/résumé.tex", 1).is_none());
        let exact = index.forward("C:/project/sections/résumé.tex", 1).unwrap();
        assert_eq!(exact.page, 1);

        // An exact match wins over any number of suffix matches, whichever
        // order the input table happens to iterate in.
        let exact_and_suffixes = UNICODE_FIXTURE.replace(
            "Input:1:C:/project/sections/résumé.tex\n",
            "Input:1:C:/project/sections/résumé.tex\nInput:7:C:/other/sections/résumé.tex\nInput:8:C:/else/sections/résumé.tex\n",
        );
        let index = sync_index(&exact_and_suffixes);
        assert_eq!(
            index.forward("C:/project/sections/résumé.tex", 1),
            Some(exact)
        );
    }

    #[test]
    fn reverse_defers_when_only_a_structural_box_encloses_the_click() {
        // A kern-only box above the text line: the click lands inside that
        // box, but no glyph in it identifies a text line.
        let text = r#"SyncTeX Version:1
Input:1:C:/project/main.tex
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
[1,1:4736286,46220574:26673152,41484288,0
(1,2:8799518,6571294:22609920,786432,0
k1,2:8799518,6571294:1000
)
(1,1:8799518,8865054:22609920,455111,127431
x1,1:11162458,8865054
)
]
}1
Postamble:
Count:6
Post scriptum:
"#;
        let index = sync_index(text);
        assert_eq!(index.reverse(1, 200., 95.), None);
        assert_eq!(index.reverse(1, 169.689255, 134.764618).unwrap().line, 1);
    }

    #[test]
    fn recorded_inputs_must_resolve_to_the_validated_project_file() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("project");
        fs::create_dir_all(dir.join("sections")).unwrap();
        fs::write(dir.join("sections/example.tex"), "Project").unwrap();
        fs::create_dir_all(profile.path().join("other/sections")).unwrap();
        fs::write(profile.path().join("other/sections/example.tex"), "Outside").unwrap();
        fs::create_dir_all(profile.path().join("sections")).unwrap();
        fs::write(profile.path().join("sections/example.tex"), "Escaped").unwrap();

        // The same recorded spellings a suffix retry could select.
        assert!(recorded_input_matches(
            &dir,
            "./sections/example.tex",
            "sections/example.tex"
        ));
        let outside = profile.path().join("other/sections/example.tex");
        assert!(!recorded_input_matches(
            &dir,
            &outside.to_string_lossy(),
            "sections/example.tex"
        ));
        assert!(!recorded_input_matches(
            &dir,
            "../sections/example.tex",
            "sections/example.tex"
        ));
        assert!(!recorded_input_matches(
            &dir,
            "C:/other/sections/example.tex",
            "sections/example.tex"
        ));
    }

    #[test]
    fn recorded_input_through_a_symlink_and_dotdot_stays_outside() {
        #[cfg(unix)]
        fn symlink_dir(target: &Path, link: &Path) -> io::Result<()> {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        fn symlink_dir(target: &Path, link: &Path) -> io::Result<()> {
            std::os::windows::fs::symlink_dir(target, link)
        }
        #[cfg(not(any(unix, windows)))]
        fn symlink_dir(_target: &Path, _link: &Path) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "no symlink_dir"))
        }

        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("project");
        fs::create_dir_all(dir.join("sections")).unwrap();
        fs::write(dir.join("sections/example.tex"), "Project").unwrap();
        // `alias` points outside the project, so the physical resolution
        // of `alias/../sections/example.tex` is profile/sections/..., even
        // though lexical `..` collapse would land on the project file.
        let external = profile.path().join("external");
        fs::create_dir_all(&external).unwrap();
        fs::create_dir_all(profile.path().join("sections")).unwrap();
        fs::write(profile.path().join("sections/example.tex"), "Outside").unwrap();
        // Rejected even before the symlink exists: on Windows the `..`
        // component defers outright, elsewhere resolution of the missing
        // alias fails instead of comparing equal to the project file.
        assert!(!recorded_input_matches(
            &dir,
            "alias/../sections/example.tex",
            "sections/example.tex"
        ));
        if symlink_dir(&external, &dir.join("alias")).is_err() {
            return;
        }
        assert!(!recorded_input_matches(
            &dir,
            "alias/../sections/example.tex",
            "sections/example.tex"
        ));

        // An alias that really points at the project's own directory
        // resolves to the validated file and is accepted.
        if symlink_dir(&dir.join("sections"), &dir.join("selfalias")).is_ok() {
            assert!(recorded_input_matches(
                &dir,
                "selfalias/example.tex",
                "sections/example.tex"
            ));
        }
    }

    #[test]
    fn reverse_uses_the_container_when_a_leaf_box_tightly_overlaps() {
        // The rule leaf tightly overlaps the click and has far less area
        // than its container, but it has no subtree to search; the
        // container's glyph must anchor the result instead of deferring.
        let text = r#"SyncTeX Version:1
Input:1:C:/project/main.tex
Output:pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
[1,1:4736286,46220574:26673152,41484288,0
(1,1:8799518,8865054:22609920,455111,127431
r1,1:11162458,8865054:100000,300000,100000
x1,1:12400362,8865054
)
]
}1
Postamble:
Count:5
Post scriptum:
"#;
        let index = sync_index(text);
        let source = index.reverse(1, 170., 133.).unwrap();
        assert_eq!(source.line, 1);
        assert!(source.file.ends_with("main.tex"), "{}", source.file);
    }

    #[test]
    fn rejects_malformed_and_unsupported_synctex() {
        let parse_gzip =
            |text: &str| SyncTexIndex::parse(std::io::Cursor::new(gzip_sync_text(text))).is_err();
        assert!(SyncTexIndex::parse(&b"not gzip"[..]).is_err());
        assert!(parse_gzip(
            &UNICODE_FIXTURE.replace("SyncTeX Version:1", "SyncTeX Version:2")
        ));
        assert!(parse_gzip(
            &UNICODE_FIXTURE.replace("x1,1:11162458", "x1,abc:11162458")
        ));
        assert!(parse_gzip(&UNICODE_FIXTURE.replace("]\n}1\n", "}1\n")));
        assert!(parse_gzip(
            &UNICODE_FIXTURE.replace("Postamble:", "Content:")
        ));
        let truncated = &gzip_sync_text(UNICODE_FIXTURE)[..20];
        assert!(SyncTexIndex::parse(std::io::Cursor::new(truncated)).is_err());
    }

    #[test]
    fn cache_reuses_until_the_file_stamp_changes() {
        let cache: SyncIndexCache = Mutex::new(VecDeque::new());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.synctex.gz");
        fs::write(&path, gzip_sync_text(UNICODE_FIXTURE)).unwrap();

        let first = cached_index_in(&cache, &path).unwrap();
        let reused = cached_index_in(&cache, &path).unwrap();
        assert!(Arc::ptr_eq(&first, &reused));

        // A rebuild replaces the file; the stamp (here forced forward so
        // the test does not depend on timestamp resolution) invalidates.
        fs::write(&path, gzip_sync_text(REAL_FIXTURE)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();
        let rebuilt = cached_index_in(&cache, &path).unwrap();
        assert!(!Arc::ptr_eq(&first, &rebuilt));
        assert!(rebuilt.forward("main.tex", 3).is_some());

        // Unparsable data is not cached: callers see `None` and fall back
        // to the synctex CLI.
        let garbage = dir.path().join("garbage.synctex.gz");
        fs::write(&garbage, b"not a synctex archive").unwrap();
        assert!(cached_index_in(&cache, &garbage).is_none());
        let unsupported = dir.path().join("unsupported.synctex.gz");
        fs::write(
            &unsupported,
            gzip_sync_text(&UNICODE_FIXTURE.replace("Version:1", "Version:2")),
        )
        .unwrap();
        assert!(cached_index_in(&cache, &unsupported).is_none());
    }

    #[test]
    fn cache_is_bounded_and_promotes_recent_entries() {
        let cache: SyncIndexCache = Mutex::new(VecDeque::new());
        let dir = tempfile::tempdir().unwrap();
        let mut kept: Vec<(std::path::PathBuf, Arc<SyncTexIndex>)> = Vec::new();
        for name in ["one", "two", "three", "four"] {
            let path = dir.path().join(format!("{name}.synctex.gz"));
            fs::write(&path, gzip_sync_text(UNICODE_FIXTURE)).unwrap();
            let index = cached_index_in(&cache, &path).unwrap();
            kept.push((path, index));
        }
        // Touching the first entry makes it most-recently used.
        assert!(Arc::ptr_eq(
            &kept[0].1,
            &cached_index_in(&cache, &kept[0].0).unwrap()
        ));
        let fifth = dir.path().join("five.synctex.gz");
        fs::write(&fifth, gzip_sync_text(UNICODE_FIXTURE)).unwrap();
        cached_index_in(&cache, &fifth).unwrap();
        assert_eq!(cache.lock().unwrap().len(), 4);
        // The touched entry survived; the least-recently used was evicted
        // and is reparsed on its next load.
        assert!(Arc::ptr_eq(
            &kept[0].1,
            &cached_index_in(&cache, &kept[0].0).unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &kept[1].1,
            &cached_index_in(&cache, &kept[1].0).unwrap()
        ));
    }

    #[test]
    fn rewrites_only_the_matching_unicode_source_spelling() {
        let profile = tempfile::tempdir().unwrap();
        fs::write(profile.path().join("résumé.tex"), "").unwrap();
        fs::write(profile.path().join("other.tex"), "").unwrap();
        let input = "SyncTeX Version:1\r\nInput:1:./résumé.tex\r\nInput:2:./other.tex\nInput:3:résumé.tex\nContent:\n";
        let mut output = Vec::new();
        rewrite_unicode_source(input.as_bytes(), &mut output, profile.path(), "résumé.tex")
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "SyncTeX Version:1\r\nInput:1:refract-sync-source.tex\r\nInput:2:./other.tex\nInput:3:refract-sync-source.tex\nContent:\n"
        );
    }

    #[test]
    fn cache_invalidates_same_length_same_mtime_and_unsettled_rebuilds() {
        let cache: SyncIndexCache = Mutex::new(VecDeque::new());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.synctex.gz");
        let first_text = UNICODE_FIXTURE;
        let second_text = UNICODE_FIXTURE.replace("x1,1:", "x1,2:");
        let gz_padded = |text: &str, pad: usize| {
            let mut encoder = flate2::GzBuilder::new()
                .extra(vec![0u8; pad])
                .write(Vec::new(), Compression::default());
            encoder.write_all(text.as_bytes()).unwrap();
            encoder.finish().unwrap()
        };
        let a = gz_padded(first_text, 1);
        let b = gz_padded(&second_text, 1);
        let target = a.len().max(b.len());
        let first_gz = gz_padded(first_text, 1 + target - a.len());
        let second_gz = gz_padded(&second_text, 1 + target - b.len());
        assert_eq!(first_gz.len(), second_gz.len());

        fs::write(&path, &first_gz).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let first = cached_index_in(&cache, &path).unwrap();
        let first_pos = first.forward("sections/résumé.tex", 1).unwrap();

        // Replace with equal-length bytes and restore the original mtime.
        fs::write(&path, &second_gz).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), first_gz.len() as u64);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);

        let rebuilt = cached_index_in(&cache, &path).unwrap();
        assert!(!Arc::ptr_eq(&first, &rebuilt));
        assert!(rebuilt.forward("sections/résumé.tex", 2).is_some());
        assert_eq!(rebuilt.forward("sections/résumé.tex", 1), None);

        // Even if a coarse filesystem leaves the entire FileStamp unchanged
        // within STABLE_STAMP_AGE, the unsettled BLAKE3 check rejects a stale
        // cached entry and reparses from disk.
        let canonical = path.canonicalize().unwrap();
        let stamp = file_stamp(&build_file(&canonical).unwrap()).unwrap();
        {
            let mut guard = cache.lock().unwrap();
            guard.clear();
            guard.push_back(CachedSyncIndex {
                path: canonical,
                stamp,
                hash: [0u8; 32],
                recorded_at: SystemTime::now(),
                index: Arc::clone(&first),
            });
        }
        let refreshed = cached_index_in(&cache, &path).unwrap();
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert_eq!(refreshed.forward("sections/résumé.tex", 1), None);
        assert_eq!(refreshed.forward("sections/résumé.tex", 2), Some(first_pos));
    }

    #[cfg(unix)]
    #[test]
    fn unicode_rewrite_and_checked_source_reject_symlink_dotdot_and_preserve_case() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("project");
        fs::create_dir_all(dir.join("sections")).unwrap();
        fs::write(dir.join("sections/résumé.tex"), "Project").unwrap();
        fs::write(dir.join("main.tex"), "Project main").unwrap();

        let external = profile.path().join("external");
        fs::create_dir_all(&external).unwrap();
        fs::create_dir_all(profile.path().join("sections")).unwrap();
        fs::write(profile.path().join("sections/résumé.tex"), "Outside").unwrap();
        fs::write(profile.path().join("main.tex"), "Outside main").unwrap();
        std::os::unix::fs::symlink(&external, dir.join("alias")).unwrap();

        let input = "SyncTeX Version:1\nInput:1:alias/../sections/résumé.tex\nInput:2:sections/résumé.tex\nContent:\n";
        let mut output = Vec::new();
        rewrite_unicode_source(input.as_bytes(), &mut output, &dir, "sections/résumé.tex").unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "SyncTeX Version:1\nInput:1:alias/../sections/résumé.tex\nInput:2:refract-sync-source.tex\nContent:\n"
        );

        assert!(checked_source_position(&dir, "alias/../main.tex", 1).is_err());
        assert_eq!(
            checked_source_position(&dir, "main.tex", 1).unwrap().file,
            "main.tex"
        );

        #[cfg(target_os = "linux")]
        {
            fs::write(dir.join("sections/café.tex"), "lower").unwrap();
            fs::write(dir.join("sections/Café.tex"), "upper").unwrap();
            let cased = "SyncTeX Version:1\nInput:1:sections/Café.tex\nInput:2:sections/café.tex\nContent:\n";
            let mut out = Vec::new();
            rewrite_unicode_source(cased.as_bytes(), &mut out, &dir, "sections/café.tex").unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "SyncTeX Version:1\nInput:1:sections/Café.tex\nInput:2:refract-sync-source.tex\nContent:\n"
            );
        }
    }
}
