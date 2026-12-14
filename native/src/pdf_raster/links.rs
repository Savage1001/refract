use crate::tex::RetainedPdf;
use hayro_syntax::{
    Pdf, PdfData,
    object::{Array, Dict, Name, Object, ObjectIdentifier, Rect, String as PdfString},
    page::Page,
};
use std::{collections::HashMap, io, panic::AssertUnwindSafe};
use url::Url;

const MAX_PAGE_LINKS: usize = 256;
// Raw annotations read per page. The link cap counts links only, so
// this cap has to be separate: pages with long highlight or comment
// lists must still reach the links after them.
const MAX_PAGE_ANNOTATIONS: usize = 4096;
const MAX_DOCUMENT_LINKS: usize = 16_384;
const MAX_DESTINATION_NODES: usize = 4096;
const MAX_URL_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq)]
pub struct PdfLink {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub target: LinkTarget,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkTarget {
    Page(u32),
    External(String),
}

pub fn retained_document_links(document: &RetainedPdf) -> io::Result<Vec<Vec<PdfLink>>> {
    document_links_from_data(document.pdf_data()?)
}

fn document_links_from_data(data: PdfData) -> io::Result<Vec<Vec<PdfLink>>> {
    // The backing data is immutable and each call owns its parser state.
    std::panic::catch_unwind(AssertUnwindSafe(move || parse_document_links(data)))
        .unwrap_or_else(|_| Err(invalid_pdf()))
}

fn invalid_pdf() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Could not read links from the PDF",
    )
}

fn parse_document_links(data: PdfData) -> io::Result<Vec<Vec<PdfLink>>> {
    let pdf = Pdf::new(data).map_err(|_| invalid_pdf())?;
    Ok(document_links_from_pdf(&pdf))
}

/// Links for every page, read from an already-parsed PDF so callers that
/// also need page sizes parse the document only once. A parser panic
/// yields no links instead of failing the caller.
pub fn document_links_from_pdf(pdf: &Pdf) -> Vec<Vec<PdfLink>> {
    std::panic::catch_unwind(AssertUnwindSafe(|| links_from_pdf(pdf))).unwrap_or_default()
}

fn links_from_pdf(pdf: &Pdf) -> Vec<Vec<PdfLink>> {
    let catalog = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id());
    let base = catalog.as_ref().and_then(|dict| {
        let uri: Dict<'_> = dict.get("URI")?;
        let base: PdfString<'_> = uri.get("Base")?;
        external_url(base.as_bytes(), None)
    });
    // Resolve page-object references to page indices in O(1) per link
    // instead of scanning every page for every destination.
    let page_index: HashMap<ObjectIdentifier, u32> = pdf
        .pages()
        .iter()
        .enumerate()
        .filter_map(|(index, page)| page.raw().obj_id().zip(u32::try_from(index).ok()))
        .collect();
    let page_count = pdf.pages().len();
    // Successfully resolved named destinations for this parse, so
    // repeated links to the same name do not walk the `/Names /Dests`
    // tree again. Misses are not retained: failed annotations do not
    // count toward the document link cap, so caching them could grow
    // this map without bound.
    let mut destinations: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut remaining = MAX_DOCUMENT_LINKS;
    pdf.pages()
        .iter()
        .map(|page| {
            let count = remaining.min(MAX_PAGE_LINKS);
            if count == 0 {
                return Vec::new();
            }
            let Some(annotations) = page.raw().get::<Array<'_>>("Annots") else {
                return Vec::new();
            };
            let links: Vec<_> = annotations
                .iter::<Dict<'_>>()
                .take(MAX_PAGE_ANNOTATIONS)
                .filter_map(|annotation| {
                    read_link(
                        catalog.as_ref(),
                        base.as_ref(),
                        page,
                        annotation,
                        &page_index,
                        page_count,
                        &mut destinations,
                    )
                })
                .take(count)
                .collect();
            remaining -= links.len();
            links
        })
        .collect()
}

fn read_link(
    catalog: Option<&Dict<'_>>,
    base: Option<&Url>,
    page: &Page<'_>,
    annotation: Dict<'_>,
    page_index: &HashMap<ObjectIdentifier, u32>,
    page_count: usize,
    destinations: &mut HashMap<Vec<u8>, u32>,
) -> Option<PdfLink> {
    if annotation.get::<Name<'_>>("Subtype")?.as_str() != "Link" {
        return None;
    }
    if annotation
        .get::<u32>("F")
        .is_some_and(|flags| flags & 0b100010 != 0)
    {
        return None;
    }
    let rect: Rect = annotation.get("Rect")?;
    let [left, top, right, bottom] = viewport_rect(page, rect)?;
    let target = if let Some(action) = annotation.get::<Dict<'_>>("A") {
        match action.get::<Name<'_>>("S")?.as_str() {
            "URI" => LinkTarget::External(
                external_url(action.get::<PdfString<'_>>("URI")?.as_bytes(), base)?.into(),
            ),
            "GoTo" => LinkTarget::Page(destination_page(
                catalog,
                action.get("D")?,
                page_index,
                page_count,
                destinations,
            )?),
            _ => return None,
        }
    } else {
        LinkTarget::Page(destination_page(
            catalog,
            annotation.get("Dest")?,
            page_index,
            page_count,
            destinations,
        )?)
    };
    Some(PdfLink {
        left,
        top,
        right,
        bottom,
        target,
    })
}

fn viewport_rect(page: &Page<'_>, rect: Rect) -> Option<[f32; 4]> {
    let (width, height) = page.render_dimensions();
    if width <= 0. || height <= 0. || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let [a, b, c, d, e, f] = page.initial_transform(true).as_coeffs();
    let mut left = f64::INFINITY;
    let mut top = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut bottom = f64::NEG_INFINITY;
    for (x, y) in [
        (rect.x0, rect.y0),
        (rect.x0, rect.y1),
        (rect.x1, rect.y0),
        (rect.x1, rect.y1),
    ] {
        let mapped_x = (a * x + c * y + e) / f64::from(width);
        let mapped_y = (b * x + d * y + f) / f64::from(height);
        if !mapped_x.is_finite() || !mapped_y.is_finite() {
            return None;
        }
        left = left.min(mapped_x);
        top = top.min(mapped_y);
        right = right.max(mapped_x);
        bottom = bottom.max(mapped_y);
    }
    let [left, top, right, bottom] =
        [left, top, right, bottom].map(|value| value.clamp(0., 1.) as f32);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

fn external_url(raw_url: &[u8], base: Option<&Url>) -> Option<Url> {
    if raw_url.is_empty()
        || raw_url.len() > MAX_URL_BYTES
        || raw_url.iter().any(u8::is_ascii_control)
    {
        return None;
    }
    let text = std::str::from_utf8(raw_url).ok()?;
    let url = Url::parse(text).ok().or_else(|| base?.join(text).ok())?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.as_str().len() <= MAX_URL_BYTES
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn destination_page(
    catalog: Option<&Dict<'_>>,
    destination: Object<'_>,
    page_index: &HashMap<ObjectIdentifier, u32>,
    page_count: usize,
    destinations: &mut HashMap<Vec<u8>, u32>,
) -> Option<u32> {
    match destination {
        Object::Array(values) => destination_array_page(values, page_index, page_count),
        Object::Name(name) => named_destination_page(
            catalog?,
            name.as_str().as_bytes(),
            page_index,
            page_count,
            destinations,
        ),
        Object::String(name) => named_destination_page(
            catalog?,
            name.as_bytes(),
            page_index,
            page_count,
            destinations,
        ),
        _ => None,
    }
}

fn named_destination_page(
    catalog: &Dict<'_>,
    name: &[u8],
    page_index: &HashMap<ObjectIdentifier, u32>,
    page_count: usize,
    destinations: &mut HashMap<Vec<u8>, u32>,
) -> Option<u32> {
    if name.is_empty() || name.len() > MAX_URL_BYTES {
        return None;
    }
    if let Some(&page) = destinations.get(name) {
        return Some(page);
    }
    let page = lookup_destination(catalog, name)
        .and_then(|values| destination_array_page(values, page_index, page_count));
    if let Some(page) = page {
        destinations.insert(name.to_vec(), page);
    }
    page
}

fn destination_array_page(
    values: Array<'_>,
    page_index: &HashMap<ObjectIdentifier, u32>,
    page_count: usize,
) -> Option<u32> {
    let page = match values.flex_iter().next::<Object<'_>>()? {
        Object::Dict(page) => usize::try_from(*page_index.get(&page.obj_id()?)?).ok()?,
        Object::Number(number) => {
            let index = number.as_f64();
            if !index.is_finite() || index < 0. || index.fract() != 0. {
                return None;
            }
            index as usize
        }
        _ => return None,
    };
    (page < page_count)
        .then(|| u32::try_from(page).ok())
        .flatten()
}

fn lookup_destination<'a>(catalog: &Dict<'a>, name: &[u8]) -> Option<Array<'a>> {
    if name.is_empty() || name.len() > MAX_URL_BYTES {
        return None;
    }
    if let Some(destinations) = catalog.get::<Dict<'_>>("Dests")
        && let Some(value) = destinations.get::<Object<'_>>(name)
    {
        return destination_array(value);
    }
    let names = catalog.get::<Dict<'_>>("Names")?.get::<Dict<'_>>("Dests")?;
    let mut budget = MAX_DESTINATION_NODES;
    search_destinations(names, name, 0, &mut budget)
}

fn destination_array(value: Object<'_>) -> Option<Array<'_>> {
    match value {
        Object::Array(values) => Some(values),
        Object::Dict(value) => value.get("D"),
        _ => None,
    }
}

/// Whether `name` falls inside a name-tree node's `/Limits` range.
/// Nodes without a well-formed `[min max]` pair of strings impose no
/// limit, so malformed limits never hide a destination.
fn name_within_limits(node: &Dict<'_>, name: &[u8]) -> bool {
    let Some(limits) = node.get::<Array<'_>>("Limits") else {
        return true;
    };
    let mut entries = limits.flex_iter();
    let (Some(min), Some(max)) = (
        entries.next::<PdfString<'_>>(),
        entries.next::<PdfString<'_>>(),
    ) else {
        return true;
    };
    let (min, max) = (min.as_bytes(), max.as_bytes());
    min > max || (min <= name && name <= max)
}

fn search_destinations<'a>(
    node: Dict<'a>,
    name: &[u8],
    depth: u8,
    budget: &mut usize,
) -> Option<Array<'a>> {
    if depth == 16 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    // Prune subtrees whose `/Limits` range cannot contain `name`. On a
    // balanced tree with bounded fanout and non-overlapping ranges
    // this visits O(log N) nodes plus the leaf scan; siblings are
    // still scanned (and charged above) one by one.
    if !name_within_limits(&node, name) {
        return None;
    }
    if let Some(names) = node.get::<Array<'_>>("Names") {
        let mut entries = names.flex_iter();
        while *budget > 0 {
            *budget -= 1;
            let key: PdfString<'_> = entries.next()?;
            let value: Object<'_> = entries.next()?;
            if key.as_bytes() == name {
                return destination_array(value);
            }
        }
    }
    for child in node.get::<Array<'_>>("Kids")?.iter::<Dict<'_>>() {
        if *budget == 0 {
            break;
        }
        if let Some(values) = search_destinations(child, name, depth + 1, budget) {
            return Some(values);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::disk_pdf_fixture;
    use std::sync::Arc;

    #[test]
    fn parses_safe_pdf_links_and_maps_page_rectangles() {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R /Names << /Dests << /Names [(chapter) [4 0 R /Fit]] >> >> >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Annots [5 0 R 6 0 R 7 0 R] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] >>",
            "<< /Type /Annot /Subtype /Link /Rect [10 40 20 60] /A << /S /URI /URI (https://example.org/paper) >> >>",
            "<< /Type /Annot /Subtype /Link /Rect [20 70 40 90] /Dest (chapter) >>",
            "<< /Type /Annot /Subtype /Link /Rect [5 5 10 10] /A << /S /URI /URI (file:///tmp/private) >> >>",
        ];
        let bytes = crate::pdf_test_fixture::document(&objects);
        let snapshot = disk_pdf_fixture(&bytes).unwrap();
        let links = retained_document_links(&RetainedPdf::Bytes(Arc::new(bytes))).unwrap();
        assert_eq!(retained_document_links(&snapshot).unwrap(), links);
        assert_eq!(links.iter().map(Vec::len).collect::<Vec<_>>(), [2, 0]);
        assert_eq!(
            links[0][0],
            PdfLink {
                left: 0.1,
                top: 0.7,
                right: 0.2,
                bottom: 0.8,
                target: LinkTarget::External("https://example.org/paper".into()),
            }
        );
        assert_eq!(links[0][1].target, LinkTarget::Page(1));
        assert!(external_url(b"https://user:fixture@localhost/", None).is_none());
        assert!(external_url(b"https://example.org/\x0A", None).is_none());
    }

    #[test]
    fn resolves_direct_and_named_destinations_across_a_limited_name_tree() {
        let objects = [
            // 1: catalog
            "<< /Type /Catalog /Pages 2 0 R /Names << /Dests 12 0 R >> >>",
            // 2: pages (four pages, indices 0..=3)
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 >>",
            // 3: page 0, carrying every link below
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Annots [7 0 R 8 0 R 9 0 R 10 0 R 11 0 R] >>",
            // 4: page 1
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] >>",
            // 5: page 2
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] >>",
            // 6: page 3
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] >>",
            // 7: direct page-reference GoTo to page 3
            "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /A << /S /GoTo /D [6 0 R /Fit] >> >>",
            // 8: named destination in the second kid to page 2
            "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /Dest (zebra) >>",
            // 9: named destination in the first kid to page 1
            "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /Dest (alpha) >>",
            // 10: present in a leaf's `/Names` below an intermediate node
            // whose `/Limits` range excludes it, so the subtree is pruned
            // and the link is dropped
            "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /Dest (mango) >>",
            // 11: GoTo naming the same destination as link 8
            "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /A << /S /GoTo /D (zebra) >> >>",
            // 12: `/Names /Dests` root with two kids
            "<< /Kids [13 0 R 14 0 R] /Limits [(alpha) (zebra)] >>",
            // 13: intermediate node; its limits deliberately exclude `mango`
            "<< /Kids [15 0 R] /Limits [(alpha) (beta)] >>",
            // 14: second kid of the root
            "<< /Limits [(m) (zebra)] /Names [(zebra) [5 0 R /Fit]] >>",
            // 15: leaf under 13; its own range includes `mango`, so only
            // pruning at the intermediate node can hide it
            "<< /Limits [(alpha) (mango)] /Names [(alpha) [4 0 R /Fit] (mango) [6 0 R /Fit]] >>",
        ];
        let bytes = crate::pdf_test_fixture::document(&objects);
        let links = retained_document_links(&RetainedPdf::Bytes(Arc::new(bytes))).unwrap();
        assert_eq!(links.iter().map(Vec::len).collect::<Vec<_>>(), [4, 0, 0, 0]);
        assert_eq!(
            links[0].iter().map(|link| &link.target).collect::<Vec<_>>(),
            [
                &LinkTarget::Page(3),
                &LinkTarget::Page(2),
                &LinkTarget::Page(1),
                &LinkTarget::Page(2),
            ]
        );
    }

    #[test]
    fn reads_links_after_more_non_link_annotations_than_the_link_cap() {
        // Page 0 puts one link behind a long highlight list, and page 1
        // puts more links than the cap behind the same list, so the cap
        // has to apply after the non-link annotations are filtered.
        let highlights = MAX_PAGE_LINKS + 44;
        let links = MAX_PAGE_LINKS + 44;
        let first_annotation = 5;
        let annotation_refs = |count: usize| {
            (0..count)
                .map(|index| format!("{} 0 R", first_annotation + index))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let first_link = first_annotation + highlights;
        let link_refs = (0..links)
            .map(|index| format!("{} 0 R", first_link + index))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Annots [{} {first_link} 0 R] >>",
                annotation_refs(highlights),
            ),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Annots [{} {link_refs}] >>",
                annotation_refs(highlights),
            ),
        ];
        objects.extend(
            (0..highlights)
                .map(|_| "<< /Type /Annot /Subtype /Highlight /Rect [10 10 20 20] >>".to_string()),
        );
        objects.extend((0..links).map(|index| {
            format!(
                "<< /Type /Annot /Subtype /Link /Rect [10 10 20 20] /A << /S /URI /URI (https://example.org/{index}) >> >>"
            )
        }));
        let bytes = crate::pdf_test_fixture::document(&objects);
        let links = retained_document_links(&RetainedPdf::Bytes(Arc::new(bytes))).unwrap();
        assert_eq!(
            links.iter().map(Vec::len).collect::<Vec<_>>(),
            [1, MAX_PAGE_LINKS]
        );
        assert_eq!(
            links[0][0].target,
            LinkTarget::External("https://example.org/0".into())
        );
        assert_eq!(
            links[1][MAX_PAGE_LINKS - 1].target,
            LinkTarget::External(format!("https://example.org/{}", MAX_PAGE_LINKS - 1))
        );
    }
}
