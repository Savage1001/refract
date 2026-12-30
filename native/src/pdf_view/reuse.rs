//! Compare only cached pages. A content stream alone isn't enough: fonts,
//! images, inherited resources and annotations can all change independently.
use super::RetainedPdf;
use hayro_syntax::{
    Pdf,
    object::{Dict, MaybeRef, Name, ObjRef, Object, Stream},
};
use std::collections::{BTreeSet, HashMap, HashSet};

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
            subset_fonts: HashMap::new(),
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
                    if a.raw().obj_id() != b.raw().obj_id() {
                        return false;
                    }
                    let mut used_subset_fonts = HashMap::new();
                    let mut touched_subset = false;
                    if !check.dict(
                        a.raw(),
                        b.raw(),
                        0,
                        DictCtx::PageTree,
                        &mut used_subset_fonts,
                        &mut touched_subset,
                    ) {
                        return false;
                    }
                    if used_subset_fonts.is_empty() {
                        return true;
                    }
                    check.verify_page_subset_fonts(a.raw(), &used_subset_fonts)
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
    /// Cached Type 1 subset comparisons keyed by indirect font object ref.
    /// `None` means the pair was not provably subset-equivalent.
    subset_fonts: HashMap<ObjRef, Option<Type1SubsetEquiv>>,
    remaining: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DictCtx {
    Normal,
    PageTree,
    /// Direct or inherited `/Resources` dictionary on a page.
    PageResources,
    /// Inside a Link annotation's `/A` or `/Next` action dict.
    LinkAction,
}

impl Comparison<'_> {
    fn dict(
        &mut self,
        a: &Dict<'_>,
        b: &Dict<'_>,
        depth: usize,
        ctx: DictCtx,
        used_subset_fonts: &mut HashMap<ObjRef, Vec<Vec<u8>>>,
        touched_subset: &mut bool,
    ) -> bool {
        if depth > 40 || a.data() != b.data() || a.obj_id() != b.obj_id() {
            return false;
        }
        // Reject dictionaries with duplicate keys even above hayro-syntax's
        // deduplication threshold (>16 entries).
        if has_duplicate_dict_keys(a.data()) {
            return false;
        }
        let page_tree = ctx == DictCtx::PageTree;
        let is_link_annot = a
            .get::<Name<'_>>(b"Subtype")
            .is_some_and(|s| s.as_str() == "Link")
            && a.get::<Name<'_>>(b"Type")
                .is_none_or(|t| t.as_str() == "Annot");
        let is_goto_action = ctx == DictCtx::LinkAction
            && a.get::<Name<'_>>(b"S")
                .is_some_and(|s| s.as_str() == "GoTo")
            && a.get::<Name<'_>>(b"Type")
                .is_none_or(|t| t.as_str() == "Action");
        let mut count = 0;
        for (key, value) in a.entries() {
            count += 1;
            // Follow the page's ancestors for inherited attributes, but
            // never walk back down into unrelated siblings.
            if page_tree && key.as_ref() == b"Kids" {
                continue;
            }
            // A link annotation's navigation destination never affects the
            // visual pixels of the page containing the link; walking into
            // `/D` or `/Dest` would chain edits on one page to every page
            // that links to it.
            if (is_link_annot && key.as_ref() == b"Dest")
                || (is_goto_action && key.as_ref() == b"D")
            {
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
            let child_ctx = if page_tree && key.as_ref() == b"Parent" {
                DictCtx::PageTree
            } else if page_tree && key.as_ref() == b"Resources" {
                DictCtx::PageResources
            } else if (is_link_annot && key.as_ref() == b"A")
                || (ctx == DictCtx::LinkAction && key.as_ref() == b"Next")
            {
                DictCtx::LinkAction
            } else {
                DictCtx::Normal
            };
            let is_page_font_map = ctx == DictCtx::PageResources && key.as_ref() == b"Font";
            if !self.visit(
                value,
                depth + 1,
                child_ctx,
                is_page_font_map,
                None,
                used_subset_fonts,
                touched_subset,
            ) {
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

    fn array(
        &mut self,
        a: &hayro_syntax::object::Array<'_>,
        depth: usize,
        ctx: DictCtx,
        used_subset_fonts: &mut HashMap<ObjRef, Vec<Vec<u8>>>,
        touched_subset: &mut bool,
    ) -> bool {
        let Some(expected) = count_raw_array_items(a.data()) else {
            return false;
        };
        let mut seen = 0;
        for item in a.raw_iter() {
            seen += 1;
            if !self.visit(
                item,
                depth + 1,
                ctx,
                false,
                None,
                used_subset_fonts,
                touched_subset,
            ) {
                return false;
            }
        }
        seen == expected
    }

    // Compare a page's `/Resources /Font` dictionary, recording any resource
    // name bound to a Type 1 font whose subset changed safely.
    fn font_dict(
        &mut self,
        a: &Dict<'_>,
        b: &Dict<'_>,
        depth: usize,
        used_subset_fonts: &mut HashMap<ObjRef, Vec<Vec<u8>>>,
        touched_subset: &mut bool,
    ) -> bool {
        if depth > 40 || a.data() != b.data() || a.obj_id() != b.obj_id() {
            return false;
        }
        if has_duplicate_dict_keys(a.data()) {
            return false;
        }
        let mut count = 0;
        for (key, value) in a.entries() {
            count += 1;
            let res_name = key.as_ref();
            if !self.visit(
                value,
                depth + 1,
                DictCtx::Normal,
                false,
                Some(res_name),
                used_subset_fonts,
                touched_subset,
            ) {
                return false;
            }
        }
        count == a.len()
    }

    // Identical raw dictionaries/arrays imply identical direct values and
    // reference numbers. Resolve indirect targets in BOTH revisions.
    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        value: MaybeRef<Object<'_>>,
        depth: usize,
        ctx: DictCtx,
        is_page_font_map: bool,
        font_resource: Option<&[u8]>,
        used_subset_fonts: &mut HashMap<ObjRef, Vec<Vec<u8>>>,
        touched_subset: &mut bool,
    ) -> bool {
        if depth > 40 || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        let ancestor = ctx == DictCtx::PageTree;
        match value {
            MaybeRef::Ref(id) => {
                if !ancestor
                    && ctx == DictCtx::Normal
                    && !is_page_font_map
                    && font_resource.is_none()
                    && self.verified.contains(&id)
                {
                    return true;
                }
                if let Some(res_name) = font_resource
                    && let Some(cached) = self.subset_fonts.get(&id)
                {
                    if cached.is_some() {
                        *touched_subset = true;
                        used_subset_fonts
                            .entry(id)
                            .or_default()
                            .push(res_name.to_vec());
                        return true;
                    }
                    return false;
                }
                let Some(a) = self.old.xref().get::<Object<'_>>(id.into()) else {
                    return false;
                };
                let Some(b) = self.new.xref().get::<Object<'_>>(id.into()) else {
                    return false;
                };
                let mut child_touched = false;
                let same = match (&a, &b) {
                    (Object::Dict(a), Object::Dict(b)) => {
                        if font_resource.is_some() {
                            self.dict(
                                a,
                                b,
                                depth,
                                DictCtx::Normal,
                                used_subset_fonts,
                                &mut child_touched,
                            )
                        } else if is_page_font_map {
                            self.font_dict(a, b, depth, used_subset_fonts, &mut child_touched)
                        } else {
                            self.dict(a, b, depth, ctx, used_subset_fonts, &mut child_touched)
                        }
                    }
                    (Object::Stream(a), Object::Stream(b)) => {
                        a.raw_data() == b.raw_data()
                            && self.dict(
                                a.dict(),
                                b.dict(),
                                depth,
                                DictCtx::Normal,
                                used_subset_fonts,
                                &mut child_touched,
                            )
                    }
                    (Object::Array(a), Object::Array(b)) => {
                        a.data() == b.data()
                            && self.array(a, depth, ctx, used_subset_fonts, &mut child_touched)
                    }
                    (a, b) => a == b,
                };
                if child_touched {
                    *touched_subset = true;
                }
                if same {
                    // Never memoize an object in `verified` if its subtree
                    // depended on a subset-diffed font: a later page sharing
                    // that object would skip `used_subset_fonts` collection.
                    if !ancestor
                        && !child_touched
                        && ctx == DictCtx::Normal
                        && !is_page_font_map
                        && font_resource.is_none()
                    {
                        self.verified.insert(id);
                    }
                    return true;
                }
                if let (Some(res_name), Object::Dict(fa), Object::Dict(fb)) =
                    (font_resource, &a, &b)
                {
                    let equiv = compare_type1_font_subset(fa, fb, self.old, self.new);
                    let ok = equiv.is_some();
                    self.subset_fonts.insert(id, equiv);
                    if ok {
                        *touched_subset = true;
                        used_subset_fonts
                            .entry(id)
                            .or_default()
                            .push(res_name.to_vec());
                        return true;
                    }
                }
                false
            }
            MaybeRef::NotRef(Object::Dict(d)) => {
                if is_page_font_map {
                    self.font_dict(&d, &d, depth, used_subset_fonts, touched_subset)
                } else {
                    self.dict(&d, &d, depth, ctx, used_subset_fonts, touched_subset)
                }
            }
            MaybeRef::NotRef(Object::Array(a)) => {
                self.array(&a, depth, ctx, used_subset_fonts, touched_subset)
            }
            MaybeRef::NotRef(Object::Stream(_)) => false,
            MaybeRef::NotRef(_) => true,
        }
    }

    fn verify_page_subset_fonts(
        &self,
        page: &Dict<'_>,
        used_subset_fonts: &HashMap<ObjRef, Vec<Vec<u8>>>,
    ) -> bool {
        // Build resource-name -> safe-byte mask for every subset-diffed font.
        // Reject if a resource name collides across two distinct objects.
        let mut safe_by_name: HashMap<&[u8], (ObjRef, &[bool; 256])> = HashMap::new();
        for (id, names) in used_subset_fonts {
            let Some(Some(equiv)) = self.subset_fonts.get(id) else {
                return false;
            };
            for name in names {
                if let Some((existing, _)) = safe_by_name.get(name.as_slice())
                    && existing != id
                {
                    return false;
                }
                safe_by_name.insert(name.as_slice(), (*id, &equiv.safe_codes));
            }
        }
        let safe_map: HashMap<&[u8], &[bool; 256]> =
            safe_by_name.into_iter().map(|(k, (_, v))| (k, v)).collect();
        let Some(contents) = page_contents_bytes(page, self.old) else {
            return false;
        };
        let image_xobjects = page_image_xobjects(page, self.old);
        content_stream_uses_only_safe_glyphs(&contents, &safe_map, &image_xobjects)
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
    skip_pdf_token_bounded(data, start, 0)
}

fn skip_pdf_token_bounded(data: &[u8], start: usize, depth: usize) -> Option<usize> {
    if depth > 64 {
        return None;
    }
    let i = skip_pdf_ws(data, start);
    let &b = data.get(i)?;
    match b {
        b'/' => skip_pdf_name(data, i).map(|(end, _)| end),
        b'(' => {
            let mut j = i + 1;
            let mut paren_depth = 1usize;
            while j < data.len() {
                match data[j] {
                    b'\\' => j += 2,
                    b'(' => {
                        paren_depth += 1;
                        j += 1;
                    }
                    b')' => {
                        paren_depth -= 1;
                        j += 1;
                        if paren_depth == 0 {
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
                j = skip_pdf_token_bounded(data, j, depth + 1)?;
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
                j = skip_pdf_token_bounded(data, j, depth + 1)?;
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
    let mut small: [&[u8]; 16] = [b""; 16];
    let mut small_len = 0usize;
    let mut overflow: Option<HashSet<&[u8]>> = None;
    loop {
        i = skip_pdf_ws(data, i);
        if data.get(i) == Some(&b'>') && data.get(i + 1) == Some(&b'>') {
            return false;
        }
        let Some((key_end, key)) = skip_pdf_name(data, i) else {
            return true;
        };
        if key.contains(&b'#') {
            return true;
        }
        if let Some(set) = &mut overflow {
            if !set.insert(key) {
                return true;
            }
        } else if small[..small_len].contains(&key) {
            return true;
        } else if small_len < small.len() {
            small[small_len] = key;
            small_len += 1;
        } else {
            let mut set: HashSet<&[u8]> = small.iter().copied().collect();
            set.insert(key);
            overflow = Some(set);
        }
        let Some(val_end) = read_pdf_object_end(data, key_end) else {
            return true;
        };
        i = val_end;
    }
}

struct Type1SubsetEquiv {
    safe_codes: [bool; 256],
}

const MAX_TYPE1_FONT_BYTES: usize = 2 * 1024 * 1024;
const MAX_PAGE_CONTENT_BYTES: usize = 4 * 1024 * 1024;

/// Strip the random 6-uppercase-letter PDF subset prefix (`XXXXXX+Family`).
fn subset_font_family(name: &[u8]) -> Option<&[u8]> {
    if name.len() > 7 && name[6] == b'+' && name[..6].iter().all(u8::is_ascii_uppercase) {
        Some(&name[7..])
    } else {
        None
    }
}

fn dict_entries_raw(data: &[u8]) -> Option<HashMap<&[u8], &[u8]>> {
    let mut i = skip_pdf_ws(data, 0);
    if data.get(i) != Some(&b'<') || data.get(i + 1) != Some(&b'<') {
        return None;
    }
    i += 2;
    let mut map = HashMap::new();
    loop {
        i = skip_pdf_ws(data, i);
        if data.get(i) == Some(&b'>') && data.get(i + 1) == Some(&b'>') {
            return Some(map);
        }
        let (key_end, key) = skip_pdf_name(data, i)?;
        if key.contains(&b'#') {
            return None;
        }
        let val_start = skip_pdf_ws(data, key_end);
        let val_end = read_pdf_object_end(data, val_start)?;
        if map.insert(key, &data[val_start..val_end]).is_some() {
            return None;
        }
        i = val_end;
    }
}

fn compare_type1_font_subset(
    a: &Dict<'_>,
    b: &Dict<'_>,
    old_pdf: &Pdf,
    new_pdf: &Pdf,
) -> Option<Type1SubsetEquiv> {
    if a.obj_id() != b.obj_id() {
        return None;
    }
    let a_entries = dict_entries_raw(a.data())?;
    let b_entries = dict_entries_raw(b.data())?;
    if a_entries.len() != b_entries.len() {
        return None;
    }
    if a.get::<Name<'_>>(b"Type")?.as_str() != "Font"
        || b.get::<Name<'_>>(b"Type")?.as_str() != "Font"
        || a.get::<Name<'_>>(b"Subtype")?.as_str() != "Type1"
        || b.get::<Name<'_>>(b"Subtype")?.as_str() != "Type1"
    {
        return None;
    }
    // Reject fonts with PDF-level Encoding overrides unless identical; for
    // safety we only match built-in PFB encodings when Encoding is omitted.
    if a_entries.contains_key(b"Encoding".as_slice())
        || b_entries.contains_key(b"Encoding".as_slice())
    {
        return None;
    }
    for (key, va) in &a_entries {
        if *key == b"BaseFont" || *key == b"FontDescriptor" {
            continue;
        }
        let vb = b_entries.get(key)?;
        if va != vb {
            return None;
        }
        if !dict_value_matches_in_both(va, old_pdf, new_pdf) {
            return None;
        }
    }
    for key in b_entries.keys() {
        if *key != b"BaseFont" && *key != b"FontDescriptor" && !a_entries.contains_key(key) {
            return None;
        }
    }
    let base_a = a.get::<Name<'_>>(b"BaseFont")?;
    let base_b = b.get::<Name<'_>>(b"BaseFont")?;
    let fam_a = subset_font_family(base_a.as_str().as_bytes())?;
    let fam_b = subset_font_family(base_b.as_str().as_bytes())?;
    if fam_a != fam_b {
        return None;
    }
    // Compare FontDescriptor dictionaries (ignoring only FontName prefix,
    // CharSet, and FontFile stream contents).
    let (desc_a_id, desc_b_id) = match (
        a.get_raw::<Object<'_>>(b"FontDescriptor")?,
        b.get_raw::<Object<'_>>(b"FontDescriptor")?,
    ) {
        (MaybeRef::Ref(da), MaybeRef::Ref(db)) if da == db => (da, db),
        _ => return None,
    };
    let desc_a = old_pdf.xref().get::<Dict<'_>>(desc_a_id.into())?;
    let desc_b = new_pdf.xref().get::<Dict<'_>>(desc_b_id.into())?;
    let da_entries = dict_entries_raw(desc_a.data())?;
    let db_entries = dict_entries_raw(desc_b.data())?;
    if da_entries.contains_key(b"FontFile2".as_slice())
        || da_entries.contains_key(b"FontFile3".as_slice())
        || db_entries.contains_key(b"FontFile2".as_slice())
        || db_entries.contains_key(b"FontFile3".as_slice())
    {
        return None;
    }
    for (key, va) in &da_entries {
        if *key == b"FontName" || *key == b"CharSet" || *key == b"FontFile" {
            continue;
        }
        let vb = db_entries.get(key)?;
        if va != vb || !dict_value_matches_in_both(va, old_pdf, new_pdf) {
            return None;
        }
    }
    for key in db_entries.keys() {
        if *key != b"FontName"
            && *key != b"CharSet"
            && *key != b"FontFile"
            && !da_entries.contains_key(key)
        {
            return None;
        }
    }
    let dname_a = desc_a.get::<Name<'_>>(b"FontName")?;
    let dname_b = desc_b.get::<Name<'_>>(b"FontName")?;
    let dfam_a = subset_font_family(dname_a.as_str().as_bytes())?;
    let dfam_b = subset_font_family(dname_b.as_str().as_bytes())?;
    if dfam_a != fam_a || dfam_b != fam_a {
        return None;
    }
    let (ff_a_id, ff_b_id) = match (
        desc_a.get_raw::<Object<'_>>(b"FontFile")?,
        desc_b.get_raw::<Object<'_>>(b"FontFile")?,
    ) {
        (MaybeRef::Ref(fa), MaybeRef::Ref(fb)) if fa == fb => (fa, fb),
        _ => return None,
    };
    let ff_a = old_pdf.xref().get::<Stream<'_>>(ff_a_id.into())?;
    let ff_b = new_pdf.xref().get::<Stream<'_>>(ff_b_id.into())?;
    let font_a = parse_type1_pfb(&ff_a)?;
    let font_b = parse_type1_pfb(&ff_b)?;
    if font_a.clear_skeleton != font_b.clear_skeleton
        || font_a.private_header != font_b.private_header
        || font_a.post_subrs != font_b.post_subrs
        || font_a.post_charstrings != font_b.post_charstrings
        || font_a.fixed_tail != font_b.fixed_tail
    {
        return None;
    }
    let mut safe_codes = [false; 256];
    let mut subr_cache: HashMap<i32, bool> = HashMap::new();
    let mut steps = 16_384usize;
    for code in 0..256 {
        let (Some(name_a), Some(name_b)) = (&font_a.encoding[code], &font_b.encoding[code]) else {
            continue;
        };
        if name_a != name_b {
            continue;
        }
        let (Some(cs_a), Some(cs_b)) = (
            font_a.charstrings.get(name_a),
            font_b.charstrings.get(name_b),
        ) else {
            continue;
        };
        if cs_a != cs_b {
            continue;
        }
        if charstring_subrs_identical(
            cs_a,
            &font_a.subrs,
            &font_b.subrs,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut subr_cache,
            0,
            &mut steps,
        ) {
            safe_codes[code] = true;
        }
    }
    Some(Type1SubsetEquiv { safe_codes })
}

/// If `raw` is an indirect reference `obj gen R`, verify the target object's
/// raw representation (and stream payload) matches in both PDFs.
fn dict_value_matches_in_both(raw: &[u8], old_pdf: &Pdf, new_pdf: &Pdf) -> bool {
    let Some(mut parts) = std::str::from_utf8(raw)
        .ok()
        .map(str::split_ascii_whitespace)
    else {
        return true;
    };
    let (Some(obj_s), Some(gen_s), Some("R"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        // Direct value: raw byte equality already proved identical.
        return true;
    };
    let (Ok(obj_num), Ok(gen_num)) = (obj_s.parse::<u32>(), gen_s.parse::<i32>()) else {
        return false;
    };
    let id = ObjRef::new(obj_num, gen_num);
    let Some(a) = old_pdf.xref().get::<Object<'_>>(id.into()) else {
        return false;
    };
    let Some(b) = new_pdf.xref().get::<Object<'_>>(id.into()) else {
        return false;
    };
    match (a, b) {
        (Object::Array(a), Object::Array(b)) => a.data() == b.data(),
        (Object::Dict(a), Object::Dict(b)) => a.data() == b.data(),
        (Object::Stream(a), Object::Stream(b)) => {
            a.raw_data() == b.raw_data() && a.dict().data() == b.dict().data()
        }
        (a, b) => a == b,
    }
}

type Type1Encoding = [Option<Vec<u8>>; 256];

struct ParsedType1 {
    clear_skeleton: Vec<u8>,
    encoding: Type1Encoding,
    private_header: Vec<u8>,
    subrs: HashMap<i32, Vec<u8>>,
    post_subrs: Vec<u8>,
    charstrings: HashMap<Vec<u8>, Vec<u8>>,
    post_charstrings: Vec<u8>,
    fixed_tail: Vec<u8>,
}

fn decrypt_type1(bytes: &[u8], init_r: u16, len_iv: usize) -> Option<Vec<u8>> {
    if bytes.len() < len_iv {
        return None;
    }
    let mut r = init_r;
    let mut out = Vec::with_capacity(bytes.len() - len_iv);
    for (idx, &c) in bytes.iter().enumerate() {
        let plain = c ^ (r >> 8) as u8;
        r = (c as u16)
            .wrapping_add(r)
            .wrapping_mul(52845)
            .wrapping_add(22719);
        if idx >= len_iv {
            out.push(plain);
        }
    }
    Some(out)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_type1_pfb(stream: &Stream<'_>) -> Option<ParsedType1> {
    let l1: usize = stream.dict().get::<u32>(b"Length1")? as usize;
    let l2: usize = stream.dict().get::<u32>(b"Length2")? as usize;
    let l3: usize = stream.dict().get::<u32>(b"Length3")? as usize;
    let expected = l1.checked_add(l2)?.checked_add(l3)?;
    if expected > MAX_TYPE1_FONT_BYTES {
        return None;
    }
    let decoded = stream.decoded().ok()?;
    if decoded.len() > MAX_TYPE1_FONT_BYTES || expected != decoded.len() {
        return None;
    }
    let clear = &decoded[..l1];
    let eexec_raw = &decoded[l1..l1 + l2];
    let fixed_tail = decoded[l1 + l2..].to_vec();
    let (clear_skeleton, encoding) = parse_type1_clear(clear)?;
    let eexec = decrypt_type1(eexec_raw, 55665, 4)?;
    // Reject explicit non-4 /lenIV values so CharString decryption is exact.
    if find_subslice(&eexec, b"/lenIV").is_some() {
        return None;
    }
    let cs_pos = find_subslice(&eexec, b"/CharStrings")?;
    let before_cs = &eexec[..cs_pos];
    let after_cs = &eexec[cs_pos + b"/CharStrings".len()..];
    // Reject duplicate /CharStrings or /Subrs definitions.
    if find_subslice(after_cs, b"/CharStrings").is_some() {
        return None;
    }
    let subrs_pos = find_subslice(before_cs, b"/Subrs")?;
    let after_subrs = &before_cs[subrs_pos + b"/Subrs".len()..];
    if find_subslice(after_subrs, b"/Subrs").is_some() {
        return None;
    }
    let private_header = before_cs[..subrs_pos].to_vec();
    let (subrs, post_subrs) = parse_type1_subrs(after_subrs)?;
    let (charstrings, post_charstrings) = parse_type1_charstrings(after_cs)?;
    Some(ParsedType1 {
        clear_skeleton,
        encoding,
        private_header,
        subrs,
        post_subrs,
        charstrings,
        post_charstrings,
        fixed_tail,
    })
}

/// Strip only the 6-char subset prefix from `/FontName /XXXXXX+...` and
/// extract `dup <code> /<name> put` lines from the `/Encoding` section.
fn parse_type1_clear(clear: &[u8]) -> Option<(Vec<u8>, Type1Encoding)> {
    let mut encoding: Type1Encoding = std::array::from_fn(|_| None);
    let mut skeleton = Vec::with_capacity(clear.len());
    let mut i = 0;
    while i < clear.len() {
        if clear[i..].starts_with(b"/FontName /") {
            skeleton.extend_from_slice(b"/FontName /");
            i += b"/FontName /".len();
            if i + 7 <= clear.len()
                && clear[i + 6] == b'+'
                && clear[i..i + 6].iter().all(u8::is_ascii_uppercase)
            {
                i += 7;
            } else {
                return None;
            }
            continue;
        }
        if clear[i..].starts_with(b"dup ")
            && let Some((code, name, next)) = parse_encoding_entry(clear, i)
        {
            encoding[code as usize] = Some(name.to_vec());
            i = next;
            continue;
        }
        skeleton.push(clear[i]);
        i += 1;
    }
    Some((skeleton, encoding))
}

fn parse_encoding_entry(data: &[u8], start: usize) -> Option<(u8, &[u8], usize)> {
    let mut i = start + 4; // skip "dup "
    let code_start = i;
    while i < data.len() && data[i].is_ascii_digit() {
        i += 1;
    }
    if i == code_start {
        return None;
    }
    let code: u8 = std::str::from_utf8(&data[code_start..i])
        .ok()?
        .parse()
        .ok()?;
    while i < data.len() && data[i] == b' ' {
        i += 1;
    }
    let (name_end, name) = skip_pdf_name(data, i)?;
    i = name_end;
    while i < data.len() && data[i] == b' ' {
        i += 1;
    }
    if !data[i..].starts_with(b"put") {
        return None;
    }
    i += 3;
    if data.get(i).is_some_and(|&b| !is_pdf_ws(b)) {
        return None;
    }
    while i < data.len() && (data[i] == b'\n' || data[i] == b'\r') {
        i += 1;
    }
    Some((code, name, i))
}

type Type1Subrs = (HashMap<i32, Vec<u8>>, Vec<u8>);
type Type1CharStrings = (HashMap<Vec<u8>, Vec<u8>>, Vec<u8>);

fn parse_type1_subrs(data: &[u8]) -> Option<Type1Subrs> {
    let mut subrs = HashMap::new();
    let mut skeleton = Vec::new();
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(b"dup ") && (i == 0 || is_pdf_ws(data[i - 1])) {
            let mut j = i + 4;
            let idx_start = j;
            while j < data.len() && data[j].is_ascii_digit() {
                j += 1;
            }
            if j == idx_start {
                return None;
            }
            let idx: i32 = std::str::from_utf8(&data[idx_start..j])
                .ok()?
                .parse()
                .ok()?;
            while j < data.len() && data[j] == b' ' {
                j += 1;
            }
            let len_start = j;
            while j < data.len() && data[j].is_ascii_digit() {
                j += 1;
            }
            if j == len_start {
                return None;
            }
            let len: usize = std::str::from_utf8(&data[len_start..j])
                .ok()?
                .parse()
                .ok()?;
            if !data[j..].starts_with(b" RD ") {
                return None;
            }
            let start_bytes = j + 4;
            let end_bytes = start_bytes.checked_add(len)?;
            if end_bytes > data.len() {
                return None;
            }
            if subrs
                .insert(idx, data[start_bytes..end_bytes].to_vec())
                .is_some()
            {
                return None;
            }
            i = end_bytes;
            continue;
        }
        skeleton.push(data[i]);
        i += 1;
    }
    Some((subrs, skeleton))
}

fn parse_type1_charstrings(data: &[u8]) -> Option<Type1CharStrings> {
    let mut out = HashMap::new();
    let mut i = 0;
    while i < data.len() && is_pdf_ws(data[i]) {
        i += 1;
    }
    // Skip `<capacity> dict dup begin` (capacity tracks subset glyph count
    // and never affects rendering).
    let cap_start = i;
    while i < data.len() && data[i].is_ascii_digit() {
        i += 1;
    }
    if i == cap_start || !data[i..].starts_with(b" dict dup begin") {
        return None;
    }
    i += b" dict dup begin".len();
    let mut in_dict = true;
    let mut skeleton = Vec::new();
    while i < data.len() {
        if in_dict && data[i..].starts_with(b"end") && is_pdf_ws(data[i - 1]) {
            in_dict = false;
        }
        if in_dict && data[i] == b'/' {
            let (name_end, name) = skip_pdf_name(data, i)?;
            let mut j = name_end;
            while j < data.len() && data[j] == b' ' {
                j += 1;
            }
            let len_start = j;
            while j < data.len() && data[j].is_ascii_digit() {
                j += 1;
            }
            if j == len_start || !data[j..].starts_with(b" RD ") {
                return None;
            }
            let len: usize = std::str::from_utf8(&data[len_start..j])
                .ok()?
                .parse()
                .ok()?;
            let start_bytes = j + 4;
            let end_bytes = start_bytes.checked_add(len)?;
            if end_bytes > data.len() {
                return None;
            }
            if out
                .insert(name.to_vec(), data[start_bytes..end_bytes].to_vec())
                .is_some()
            {
                return None;
            }
            i = end_bytes;
            continue;
        }
        if !in_dict {
            skeleton.push(data[i]);
        }
        i += 1;
    }
    Some((out, skeleton))
}

/// Transitively verifies that every static `callsubr` reached from `encrypted`
/// resolves to byte-identical subroutine programs in both fonts. Shares the
/// Type 1 operand stack across `callsubr`/`return` so the standard Adobe
/// hint-replacement wrapper (`1 3 callothersubr pop callsubr return`) resolves
/// to its literal subr argument. Rejects dynamic/computed targets.
#[allow(clippy::too_many_arguments)]
fn charstring_subrs_identical(
    encrypted: &[u8],
    subrs_a: &HashMap<i32, Vec<u8>>,
    subrs_b: &HashMap<i32, Vec<u8>>,
    stack: &mut Vec<Option<i32>>,
    ps_stack: &mut Vec<Option<i32>>,
    cache: &mut HashMap<i32, bool>,
    depth: usize,
    steps: &mut usize,
) -> bool {
    if depth > 16 || *steps == 0 || stack.len() > 64 || ps_stack.len() > 64 {
        return false;
    }
    let Some(code) = decrypt_type1(encrypted, 4330, 4) else {
        return false;
    };
    let mut i = 0;
    while i < code.len() {
        if *steps == 0 {
            return false;
        }
        *steps -= 1;
        let b = code[i];
        match b {
            32..=246 => {
                stack.push(Some(i32::from(b) - 139));
                i += 1;
            }
            247..=250 => {
                let Some(&b1) = code.get(i + 1) else {
                    return false;
                };
                stack.push(Some((i32::from(b) - 247) * 256 + i32::from(b1) + 108));
                i += 2;
            }
            251..=254 => {
                let Some(&b1) = code.get(i + 1) else {
                    return false;
                };
                stack.push(Some(-(i32::from(b) - 251) * 256 - i32::from(b1) - 108));
                i += 2;
            }
            255 => {
                let Some(slice) = code.get(i + 1..i + 5) else {
                    return false;
                };
                let val = i32::from_be_bytes(slice.try_into().unwrap());
                stack.push(Some(val));
                i += 5;
            }
            10 => {
                // callsubr
                let Some(Some(idx)) = stack.pop() else {
                    return false;
                };
                // Only memoize pure subrs entered with empty stacks so a
                // cached result can never hide caller-stack dependencies.
                let pure_entry = stack.is_empty() && ps_stack.is_empty();
                let ok = if pure_entry && let Some(&cached) = cache.get(&idx) {
                    stack.clear();
                    ps_stack.clear();
                    cached
                } else {
                    let identical = match (subrs_a.get(&idx), subrs_b.get(&idx)) {
                        (Some(sa), Some(sb)) if sa == sb => charstring_subrs_identical(
                            sa,
                            subrs_a,
                            subrs_b,
                            stack,
                            ps_stack,
                            cache,
                            depth + 1,
                            steps,
                        ),
                        _ => false,
                    };
                    if pure_entry {
                        cache.insert(idx, identical);
                    }
                    identical
                };
                if !ok {
                    return false;
                }
                i += 1;
            }
            11 => {
                // return
                return true;
            }
            12 => {
                let Some(&op2) = code.get(i + 1) else {
                    return false;
                };
                match op2 {
                    6 => {
                        // `seac` draws composite glyphs from StandardEncoding;
                        // conservatively reject instead of assuming unchanged.
                        return false;
                    }
                    16 => {
                        // Standard Adobe Type 1 hint-replacement call:
                        // `<subr> 1 3 callothersubr` moves `<subr>` to PS stack.
                        if stack.len() >= 3
                            && stack[stack.len() - 1] == Some(3)
                            && stack[stack.len() - 2] == Some(1)
                        {
                            stack.pop();
                            stack.pop();
                            let arg = stack.pop().flatten();
                            ps_stack.push(arg);
                            stack.clear();
                        } else {
                            stack.clear();
                            ps_stack.clear();
                        }
                    }
                    17 => {
                        // pop from PostScript stack onto Type 1 stack
                        stack.push(ps_stack.pop().flatten());
                    }
                    _ => {
                        stack.clear();
                    }
                }
                i += 2;
            }
            _ => {
                stack.clear();
                i += 1;
            }
        }
    }
    true
}

fn page_contents_bytes(page: &Dict<'_>, pdf: &Pdf) -> Option<Vec<u8>> {
    let contents = page.get_raw::<Object<'_>>(b"Contents")?;
    let mut out = Vec::new();
    let append_stream = |id: ObjRef, out: &mut Vec<u8>| -> Option<()> {
        let stream = pdf.xref().get::<Stream<'_>>(id.into())?;
        let decoded = stream.decoded().ok()?;
        if out.len().checked_add(decoded.len())?.checked_add(1)? > MAX_PAGE_CONTENT_BYTES {
            return None;
        }
        out.extend_from_slice(&decoded);
        out.push(b'\n');
        Some(())
    };
    const MAX_CONTENT_STREAMS: usize = 128;
    match contents {
        MaybeRef::Ref(id) => {
            if let Some(arr) = pdf.xref().get::<hayro_syntax::object::Array<'_>>(id.into()) {
                for (count, item) in arr.raw_iter().enumerate() {
                    if count >= MAX_CONTENT_STREAMS {
                        return None;
                    }
                    let MaybeRef::Ref(sid) = item else {
                        return None;
                    };
                    append_stream(sid, &mut out)?;
                }
            } else {
                append_stream(id, &mut out)?;
            }
        }
        MaybeRef::NotRef(Object::Array(arr)) => {
            for (count, item) in arr.raw_iter().enumerate() {
                if count >= MAX_CONTENT_STREAMS {
                    return None;
                }
                let MaybeRef::Ref(sid) = item else {
                    return None;
                };
                append_stream(sid, &mut out)?;
            }
        }
        _ => return None,
    }
    Some(out)
}

fn page_image_xobjects(page: &Dict<'_>, pdf: &Pdf) -> HashSet<Vec<u8>> {
    let mut images = HashSet::new();
    let Some(resources) = page.get::<Dict<'_>>(b"Resources") else {
        return images;
    };
    let Some(xobjects) = resources.get::<Dict<'_>>(b"XObject") else {
        return images;
    };
    if has_duplicate_dict_keys(xobjects.data()) {
        return images;
    }
    for (name, value) in xobjects.entries() {
        if name.as_ref().contains(&b'#') {
            continue;
        }
        let is_image = match value {
            MaybeRef::Ref(id) => pdf
                .xref()
                .get::<Stream<'_>>(id.into())
                .and_then(|s| s.dict().get::<Name<'_>>(b"Subtype"))
                .is_some_and(|sub| sub.as_str() == "Image"),
            MaybeRef::NotRef(_) => false,
        };
        if is_image {
            images.insert(name.as_ref().to_vec());
        }
    }
    images
}

/// Scans a PDF page content stream and verifies that every text byte drawn
/// under a subset-diffed font is in that font's `safe_codes` table. Allows
/// `Do` only for verified Image XObjects (which cannot draw fonts); rejects
/// Form XObjects and inline images (`BI`) conservatively.
fn content_stream_uses_only_safe_glyphs(
    data: &[u8],
    safe_by_name: &HashMap<&[u8], &[bool; 256]>,
    image_xobjects: &HashSet<Vec<u8>>,
) -> bool {
    let mut current_font: Option<&[u8]> = None;
    let mut font_stack: Vec<Option<&[u8]>> = Vec::new();
    let mut last_name: Option<&[u8]> = None;
    let mut in_array = false;
    let mut pending_strings: Vec<Vec<u8>> = Vec::new();
    let mut i = 0;
    while i < data.len() {
        i = skip_pdf_ws(data, i);
        let Some(&b) = data.get(i) else {
            break;
        };
        match b {
            b'/' => {
                let Some((end, name)) = skip_pdf_name(data, i) else {
                    return false;
                };
                if name.contains(&b'#') {
                    return false;
                }
                last_name = Some(name);
                i = end;
            }
            b'(' => {
                let Some((bytes, end)) = parse_pdf_literal_string(data, i) else {
                    return false;
                };
                pending_strings.push(bytes);
                i = end;
            }
            b'<' if data.get(i + 1) == Some(&b'<') => {
                let Some(end) = skip_pdf_token(data, i) else {
                    return false;
                };
                i = end;
            }
            b'<' => {
                let Some((bytes, end)) = parse_pdf_hex_string(data, i) else {
                    return false;
                };
                pending_strings.push(bytes);
                i = end;
            }
            b'[' => {
                in_array = true;
                i += 1;
            }
            b']' => {
                in_array = false;
                i += 1;
            }
            b'{' | b'}' | b'>' | b')' => return false,
            _ => {
                let start = i;
                while i < data.len() && !is_pdf_ws(data[i]) && !is_pdf_delim(data[i]) {
                    i += 1;
                }
                let tok = &data[start..i];
                match tok {
                    b"q" => font_stack.push(current_font),
                    b"Q" => current_font = font_stack.pop().unwrap_or(None),
                    b"Tf" => {
                        let Some(name) = last_name.take() else {
                            return false;
                        };
                        current_font = Some(name);
                        pending_strings.clear();
                    }
                    b"Tj" | b"TJ" | b"'" | b"\"" => {
                        if !pending_strings.is_empty() {
                            let Some(font_name) = current_font else {
                                return false;
                            };
                            if let Some(safe) = safe_by_name.get(font_name) {
                                for s in &pending_strings {
                                    if s.iter().any(|&ch| !safe[ch as usize]) {
                                        return false;
                                    }
                                }
                            }
                            pending_strings.clear();
                        }
                    }
                    b"Do" => {
                        let Some(name) = last_name.take() else {
                            return false;
                        };
                        if !image_xobjects.contains(name) {
                            return false;
                        }
                    }
                    b"BI" => return false,
                    _ => {
                        let is_literal = tok == b"true"
                            || tok == b"false"
                            || tok == b"null"
                            || tok.iter().all(|c| {
                                c.is_ascii_digit() || *c == b'-' || *c == b'+' || *c == b'.'
                            });
                        if !is_literal {
                            if in_array {
                                return false;
                            }
                            pending_strings.clear();
                        }
                    }
                }
            }
        }
    }
    true
}

fn parse_pdf_literal_string(data: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let mut i = start + 1;
    let mut depth = 1usize;
    let mut out = Vec::new();
    while i < data.len() {
        let b = data[i];
        match b {
            b'\\' => {
                i += 1;
                let &esc = data.get(i)?;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b'\r' => {
                        if data.get(i + 1) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = esc - b'0';
                        for _ in 0..2 {
                            if let Some(&d) = data.get(i + 1)
                                && (b'0'..=b'7').contains(&d)
                            {
                                val = val.wrapping_mul(8).wrapping_add(d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        out.push(val);
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some((out, i));
                }
                out.push(b')');
            }
            b'\r' => {
                // PDF 1.7 §7.3.4.2: unescaped CR and CRLF normalize to LF (0x0A).
                if data.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                out.push(b'\n');
                i += 1;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

fn parse_pdf_hex_string(data: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let mut i = start + 1;
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b == b'>' {
            if let Some(h) = high {
                out.push(h << 4);
            }
            return Some((out, i));
        }
        if is_pdf_ws(b) {
            continue;
        }
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        if let Some(h) = high.take() {
            out.push((h << 4) | nibble);
        } else {
            high = Some(nibble);
        }
    }
    None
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
    fn goto_link_to_edited_page_does_not_invalidate_linking_page() {
        let make = |page2_stream: &str| {
            RetainedPdf::Bytes(Arc::new(document(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 612 792] >>",
                "<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [7 0 R] >>",
                "<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>",
                "<< /Length 3 >>\nstream\nq Q\nendstream",
                &format!("<< /Length 3 >>\nstream\n{page2_stream}\nendstream"),
                "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /A << /Type /Action /S /GoTo /D [4 0 R /XYZ null 720 null] >> >>",
            ])))
        };
        assert_eq!(
            unchanged(&make("q Q"), &make("Q q"), &[0, 1]),
            BTreeSet::from([0])
        );
    }

    #[test]
    fn allows_image_xobject_do_and_rejects_form_xobject_do() {
        let mut safe_codes = [false; 256];
        safe_codes[b'a' as usize] = true;
        let mut safe_by_name: HashMap<&[u8], &[bool; 256]> = HashMap::new();
        safe_by_name.insert(b"F1", &safe_codes);
        let mut images = HashSet::new();
        images.insert(b"Im1".to_vec());

        assert!(content_stream_uses_only_safe_glyphs(
            b"BT /F1 12 Tf (a) Tj ET /Im1 Do",
            &safe_by_name,
            &images
        ));
        assert!(!content_stream_uses_only_safe_glyphs(
            b"BT /F1 12 Tf (a) Tj ET /Fm1 Do",
            &safe_by_name,
            &images
        ));
        assert!(!content_stream_uses_only_safe_glyphs(
            b"BT /F1 12 Tf (b) Tj ET /Im1 Do",
            &safe_by_name,
            &images
        ));
        assert!(!content_stream_uses_only_safe_glyphs(
            b"BT /F1 12 Tf (a) Tj ET Do",
            &safe_by_name,
            &images
        ));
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
