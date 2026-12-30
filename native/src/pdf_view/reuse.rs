//! Compare only cached pages. A content stream alone isn't enough: fonts,
//! images, inherited resources and annotations can all change independently.
use super::RetainedPdf;
use hayro_syntax::{
    Pdf,
    object::{Dict, MaybeRef, ObjRef, Object},
};
use std::collections::{BTreeSet, HashSet};

pub(super) fn unchanged(old: &RetainedPdf, new: &RetainedPdf, candidates: &[u32]) -> BTreeSet<u32> {
    // Keep validation bounded on the way to first paint. Avoid mapping
    // two large file snapshots just to decide whether to reuse a bitmap.
    if candidates.is_empty()
        || ![old, new]
            .iter()
            .all(|pdf| matches!(pdf, RetainedPdf::Bytes(bytes) if bytes.len() <= 16 * 1024 * 1024))
    {
        return BTreeSet::new();
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (RetainedPdf::Bytes(old_raw), RetainedPdf::Bytes(new_raw)) = (old, new) else {
            return None;
        };
        // Skip encrypted PDFs: raw ciphertext and decryption failures cannot
        // be reliably compared for visual equivalence.
        if old_raw.windows(8).any(|w| w == b"/Encrypt")
            || new_raw.windows(8).any(|w| w == b"/Encrypt")
        {
            return None;
        }
        let old = Pdf::new(old.pdf_data().ok()?).ok()?;
        let new = Pdf::new(new.pdf_data().ok()?).ok()?;
        if old.version() != new.version() || old.pages().len() != new.pages().len() {
            return None;
        }
        // Limit reuse to ordinary static documents. Forms, optional content
        // and output intents can affect page appearance via the catalog.
        for pdf in [&old, &new] {
            let root = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id())?;
            if !root.keys().all(|key| {
                matches!(
                    key.as_ref(),
                    b"Type"
                        | b"Pages"
                        | b"Names"
                        | b"Outlines"
                        | b"PageMode"
                        | b"Metadata"
                        | b"OpenAction"
                        | b"PageLabels"
                )
            }) {
                return None;
            }
        }
        let mut check = Comparison {
            old: &old,
            new: &new,
            verified: HashSet::new(),
            remaining: 32768,
        };
        Some(
            candidates
                .iter()
                .copied()
                .filter(|&index| {
                    let Some(a) = old.pages().get(index as usize) else {
                        return false;
                    };
                    let Some(b) = new.pages().get(index as usize) else {
                        return false;
                    };
                    a.raw().obj_id() == b.raw().obj_id() && check.dict(a.raw(), b.raw(), 0, true)
                })
                .collect(),
        )
    }))
    .ok()
    .flatten()
    .unwrap_or_default()
}

struct Comparison<'a> {
    old: &'a Pdf,
    new: &'a Pdf,
    verified: HashSet<ObjRef>,
    remaining: usize,
}

impl Comparison<'_> {
    fn dict(&mut self, a: &Dict<'_>, b: &Dict<'_>, depth: usize, page_tree: bool) -> bool {
        if depth > 40 || a.data() != b.data() || a.obj_id() != b.obj_id() {
            return false;
        }
        // Reject dictionaries with duplicate keys even above hayro-syntax's
        // deduplication threshold (>16 entries).
        if has_duplicate_dict_keys(a.data()) {
            return false;
        }
        let mut count = 0;
        for (key, value) in a.entries() {
            count += 1;
            // Follow the page's ancestors for inherited attributes, but
            // never walk back down into unrelated siblings.
            if page_tree && key.as_ref() == b"Kids" {
                continue;
            }
            if page_tree && key.as_ref() == b"Parent" {
                let Some(child_id) = a.obj_id() else {
                    return false;
                };
                if !self.parent_contains_kid(&value, child_id) {
                    return false;
                }
            }
            if !self.visit(value, depth + 1, page_tree && key.as_ref() == b"Parent") {
                return false;
            }
        }
        count == a.len()
    }

    fn parent_contains_kid(
        &self,
        parent: &MaybeRef<Object<'_>>,
        child_id: hayro_syntax::object::ObjectIdentifier,
    ) -> bool {
        let MaybeRef::Ref(parent_ref) = parent else {
            return false;
        };
        let contains = |pdf: &Pdf| {
            let Some(dict) = pdf.xref().get::<Dict<'_>>((*parent_ref).into()) else {
                return false;
            };
            let Some(kids) = dict.get::<hayro_syntax::object::Array<'_>>(b"Kids") else {
                return false;
            };
            kids.raw_iter().any(|item| match item {
                MaybeRef::Ref(kid) => hayro_syntax::object::ObjectIdentifier::from(kid) == child_id,
                MaybeRef::NotRef(_) => false,
            })
        };
        contains(self.old) && contains(self.new)
    }

    fn array(&mut self, a: &hayro_syntax::object::Array<'_>, depth: usize) -> bool {
        let Some(expected) = count_raw_array_items(a.data()) else {
            return false;
        };
        let mut seen = 0;
        for item in a.raw_iter() {
            seen += 1;
            if !self.visit(item, depth + 1, false) {
                return false;
            }
        }
        seen == expected
    }

    // Identical raw dictionaries/arrays imply identical direct values and
    // reference numbers. Resolve indirect targets in BOTH revisions.
    fn visit(&mut self, value: MaybeRef<Object<'_>>, depth: usize, ancestor: bool) -> bool {
        if depth > 40 || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        match value {
            MaybeRef::Ref(id) => {
                if !ancestor && self.verified.contains(&id) {
                    return true;
                }
                let Some(a) = self.old.xref().get::<Object<'_>>(id.into()) else {
                    return false;
                };
                let Some(b) = self.new.xref().get::<Object<'_>>(id.into()) else {
                    return false;
                };
                let same = match (a, b) {
                    (Object::Dict(a), Object::Dict(b)) => self.dict(&a, &b, depth, ancestor),
                    (Object::Stream(a), Object::Stream(b)) => {
                        a.raw_data() == b.raw_data() && self.dict(a.dict(), b.dict(), depth, false)
                    }
                    (Object::Array(a), Object::Array(b)) => {
                        a.data() == b.data() && self.array(&a, depth)
                    }
                    (a, b) => a == b,
                };
                if same && !ancestor {
                    self.verified.insert(id);
                }
                same
            }
            MaybeRef::NotRef(Object::Dict(d)) => self.dict(&d, &d, depth, false),
            MaybeRef::NotRef(Object::Array(a)) => self.array(&a, depth),
            MaybeRef::NotRef(Object::Stream(_)) => false,
            MaybeRef::NotRef(_) => true,
        }
    }
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn skip_pdf_ws(data: &[u8], mut i: usize) -> usize {
    while i < data.len() {
        if is_pdf_ws(data[i]) {
            i += 1;
        } else if data[i] == b'%' {
            while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                i += 1;
            }
        } else {
            break;
        }
    }
    i
}

fn skip_pdf_name(data: &[u8], start: usize) -> Option<(usize, &[u8])> {
    if data.get(start) != Some(&b'/') {
        return None;
    }
    let mut i = start + 1;
    while i < data.len() && !is_pdf_ws(data[i]) && !is_pdf_delim(data[i]) {
        i += 1;
    }
    Some((i, &data[start + 1..i]))
}

fn skip_pdf_token(data: &[u8], start: usize) -> Option<usize> {
    let i = skip_pdf_ws(data, start);
    let &b = data.get(i)?;
    match b {
        b'/' => skip_pdf_name(data, i).map(|(end, _)| end),
        b'(' => {
            let mut j = i + 1;
            let mut depth = 1usize;
            while j < data.len() {
                match data[j] {
                    b'\\' => j += 2,
                    b'(' => {
                        depth += 1;
                        j += 1;
                    }
                    b')' => {
                        depth -= 1;
                        j += 1;
                        if depth == 0 {
                            return Some(j);
                        }
                    }
                    _ => j += 1,
                }
            }
            None
        }
        b'<' if data.get(i + 1) == Some(&b'<') => {
            let mut j = i + 2;
            loop {
                j = skip_pdf_ws(data, j);
                if data.get(j) == Some(&b'>') && data.get(j + 1) == Some(&b'>') {
                    return Some(j + 2);
                }
                j = skip_pdf_token(data, j)?;
            }
        }
        b'<' => {
            let mut j = i + 1;
            while j < data.len() {
                if data[j] == b'>' {
                    return Some(j + 1);
                }
                j += 1;
            }
            None
        }
        b'[' => {
            let mut j = i + 1;
            loop {
                j = skip_pdf_ws(data, j);
                if data.get(j) == Some(&b']') {
                    return Some(j + 1);
                }
                j = skip_pdf_token(data, j)?;
            }
        }
        b'>' | b']' | b')' => None,
        _ => {
            let mut j = i + 1;
            while j < data.len() && !is_pdf_ws(data[j]) && !is_pdf_delim(data[j]) {
                j += 1;
            }
            Some(j)
        }
    }
}

fn read_pdf_object_end(data: &[u8], start: usize) -> Option<usize> {
    let i = skip_pdf_ws(data, start);
    let end1 = skip_pdf_token(data, i)?;
    // Collapse indirect reference triple `obj gen R` into one item.
    if data[i..end1].iter().all(u8::is_ascii_digit) {
        let g_start = skip_pdf_ws(data, end1);
        if let Some(g_end) = skip_pdf_token(data, g_start)
            && data[g_start..g_end].iter().all(u8::is_ascii_digit)
        {
            let r_start = skip_pdf_ws(data, g_end);
            if data.get(r_start) == Some(&b'R')
                && data
                    .get(r_start + 1)
                    .is_none_or(|&b| is_pdf_ws(b) || is_pdf_delim(b))
            {
                return Some(r_start + 1);
            }
        }
    }
    Some(end1)
}

/// Returns `true` if a raw PDF dictionary has duplicate keys or malformed syntax.
fn has_duplicate_dict_keys(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let mut i = skip_pdf_ws(data, 0);
    if data.get(i) != Some(&b'<') || data.get(i + 1) != Some(&b'<') {
        return true;
    }
    i += 2;
    let mut keys = HashSet::new();
    loop {
        i = skip_pdf_ws(data, i);
        if data.get(i) == Some(&b'>') && data.get(i + 1) == Some(&b'>') {
            return false;
        }
        let Some((key_end, key)) = skip_pdf_name(data, i) else {
            return true;
        };
        if !keys.insert(key) {
            return true;
        }
        let Some(val_end) = read_pdf_object_end(data, key_end) else {
            return true;
        };
        i = val_end;
    }
}

/// Counts top-level items in `Array::data()` (which excludes outer `[`/`]`);
/// returns `None` on malformed syntax.
fn count_raw_array_items(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    let mut count = 0;
    loop {
        i = skip_pdf_ws(data, i);
        if i >= data.len() {
            return Some(count);
        }
        i = read_pdf_object_end(data, i)?;
        count += 1;
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::pdf_test_fixture::document;
    use std::sync::Arc;

    fn fixture(first: &str, font: &str) -> RetainedPdf {
        RetainedPdf::Bytes(Arc::new(document(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >> >>",
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>",
            &format!("<< /Length 3 >>\nstream\n{first}\nendstream"),
            "<< /Length 3 >>\nstream\nq Q\nendstream",
            &format!("<< /Type /Font /Subtype /Type1 /BaseFont /{font} >>"),
        ])))
    }

    #[test]
    fn checks_streams_and_inherited_fonts() {
        let old = fixture("q Q", "Helvetica");
        assert_eq!(
            unchanged(&old, &fixture("Q q", "Helvetica"), &[0, 1, 2]),
            BTreeSet::from([1])
        );
        assert!(unchanged(&old, &fixture("q Q", "Courier"), &[0, 1]).is_empty());
        assert!(unchanged(&old, &RetainedPdf::Bytes(Arc::default()), &[0, 1]).is_empty());
    }

    #[test]
    fn rejects_duplicate_keys_unreadable_arrays_and_encrypt() {
        let mut dict = String::from("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica");
        for i in 0..18 {
            dict.push_str(&format!(" /Extra{i} {i}"));
        }
        dict.push_str(" /BaseFont /Courier >>");
        assert!(has_duplicate_dict_keys(dict.as_bytes()));
        assert!(!has_duplicate_dict_keys(b""));
        assert_eq!(count_raw_array_items(b" --1 5 0 R "), Some(2));
        assert_eq!(count_raw_array_items(b" 1 0 R 2 0 R "), Some(2));

        let make = |annots: &str, font: &str| {
            RetainedPdf::Bytes(Arc::new(document(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
                &format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Annots {annots} >>"),
                "<< /Length 3 >>\nstream\nq Q\nendstream",
                &format!("<< /Type /Font /Subtype /Type1 /BaseFont /{font} >>"),
            ])))
        };
        let a = make("[ --1 5 0 R ]", "Helvetica");
        let b = make("[ --1 5 0 R ]", "Courier");
        assert!(unchanged(&a, &b, &[0]).is_empty());
    }

    /// Set REFRACT_PDF_BEFORE and REFRACT_PDF_AFTER to two revisions with
    /// a change on the middle page. Run with --ignored --nocapture.
    #[test]
    #[ignore]
    fn benchmark_preview() {
        use super::super::{PageRequest, pdf_worker_test_lock, windows_pdf::*};
        use std::time::Instant;
        let _guard = pdf_worker_test_lock();
        let load = |name| {
            RetainedPdf::Bytes(Arc::new(
                std::fs::read(std::env::var_os(name).unwrap()).unwrap(),
            ))
        };
        let a = load("REFRACT_PDF_BEFORE");
        let b = load("REFRACT_PDF_AFTER");
        let count = read_page_sizes(&a).unwrap().len() as u32;
        let middle = count / 2;
        let indices: Vec<_> = (middle.saturating_sub(3)..(middle + 4).min(count)).collect();
        let mut times = [Vec::new(), Vec::new()];
        for i in 0..12 {
            for mode in [i % 2, 1 - i % 2] {
                forget_cached_documents();
                let generation = cache_generation();
                let start = Instant::now();
                let elapsed = || start.elapsed().as_secs_f64() * 1000.;
                let render = |index| {
                    raster_retained_pdf_at_generation(
                        &b,
                        PageRequest {
                            index,
                            width: Some(900.),
                            height: None,
                            display_scale: 1.5,
                            pixel_budget: 4_000_000,
                        },
                        generation,
                    )
                    .unwrap()
                };
                let hits = if mode == 1 {
                    unchanged(&a, &b, &indices)
                } else {
                    BTreeSet::new()
                };
                let compare = elapsed();
                if mode == 0 {
                    read_page_sizes(&b).unwrap();
                }
                let ready = elapsed();
                if !hits.contains(&middle) {
                    render(middle);
                }
                let first = elapsed();
                if mode == 1 {
                    read_page_sizes(&b).unwrap();
                }
                for &index in &indices {
                    if index != middle && !hits.contains(&index) {
                        render(index);
                    }
                }
                if i >= 2 {
                    times[mode].push([compare, ready, first, elapsed()]);
                }
                if i == 1 && mode == 1 {
                    println!("{count} pages, hits {hits:?}");
                }
            }
        }
        for samples in times {
            let medians = [0, 1, 2, 3].map(|k| {
                let mut v = samples.iter().map(|s| s[k]).collect::<Vec<_>>();
                v.sort_by(f64::total_cmp);
                (v[4] + v[5]) / 2.
            });
            println!("median ms [compare, before raster, first, cache] {medians:.2?}");
        }
    }
}
